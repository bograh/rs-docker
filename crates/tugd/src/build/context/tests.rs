use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};

use futures::stream;
use tug_api::ErrorCode;

use super::*;
use crate::daemon::Daemon;

/// One tar member, written with raw names so `..` and absolute names get through.
pub(crate) enum Member<'a> {
    File(&'a str, &'a [u8], u32),
    Dir(&'a str, u64),
    Symlink(&'a str, &'a str),
    Hard(&'a str, &'a str),
    Fifo(&'a str),
}

/// A tar of `members`, with its end marker.
pub(crate) fn tar_of(members: &[Member<'_>]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for m in members {
        let mut h = tar::Header::new_old();
        let (name, kind, mode, data, link, mtime): (&str, _, u32, &[u8], Option<&str>, u64) = match *m {
            Member::File(n, data, mode) => (n, tar::EntryType::Regular, mode, data, None, 1_600_000_000),
            Member::Dir(n, mtime) => (n, tar::EntryType::Directory, 0o755, &[], None, mtime),
            Member::Symlink(n, to) => (n, tar::EntryType::Symlink, 0o777, &[], Some(to), 1_600_000_000),
            Member::Hard(n, to) => (n, tar::EntryType::Link, 0o644, &[], Some(to), 1_600_000_000),
            Member::Fifo(n) => (n, tar::EntryType::Fifo, 0o644, &[], None, 1_600_000_000),
        };
        let old = h.as_old_mut();
        old.name[..name.len()].copy_from_slice(name.as_bytes());
        if let Some(link) = link {
            old.linkname[..link.len()].copy_from_slice(link.as_bytes());
        }
        h.set_entry_type(kind);
        h.set_mode(mode);
        h.set_size(data.len() as u64);
        h.set_mtime(mtime);
        h.set_uid(0);
        h.set_gid(0);
        h.set_cksum();
        b.append(&h, data).unwrap();
    }
    b.into_inner().unwrap()
}

/// A body of `chunks`, each `Ok` or an error.
pub(crate) fn body_of(chunks: Vec<io::Result<Vec<u8>>>) -> Body {
    Body::from_stream(stream::iter(chunks.into_iter().map(|c| c.map(Bytes::from))))
}

fn frame(req: &BuildRequest) -> Vec<u8> {
    let json = serde_json::to_vec(req).unwrap();
    let mut out = (json.len() as u32).to_be_bytes().to_vec();
    out.extend(json);
    out
}

async fn extract_into(dir: &BuildDir, body: Body) -> Result<u64, ApiError> {
    extract(BodyStream::new(body), dir).await
}

#[tokio::test]
async fn the_frame_may_be_split_anywhere() {
    let req = BuildRequest { dockerfile: "FROM scratch\n".into(), tags: vec!["a".into()], ..Default::default() };
    let mut bytes = frame(&req);
    bytes.extend(b"tail");
    // One byte per chunk.
    let body = body_of(bytes.iter().map(|b| Ok(vec![*b])).collect());
    let (got, rest) = read_request(body).await.unwrap();
    assert_eq!(got, req);
    let mut tail = Vec::new();
    let mut rest = rest;
    while let Some(c) = rest.next().await {
        tail.extend(c.unwrap());
    }
    assert_eq!(tail, b"tail");
}

#[tokio::test]
async fn frame_errors() {
    let e = read_request(body_of(vec![Ok(vec![0, 0])])).await.unwrap_err();
    assert_eq!((e.code, e.message.as_str()), (ErrorCode::Invalid, "the build request is truncated"));
    let e = read_request(body_of(vec![Ok(vec![0, 0, 0, 2, b'{'])])).await.unwrap_err();
    assert_eq!(e.message, "the build request is truncated");
    let e = read_request(body_of(vec![Ok(vec![0, 0, 0, 2, b'{', b'}'])])).await.unwrap_err();
    assert!(e.message.starts_with("invalid build request: missing field"), "{}", e.message);
    let e = read_request(body_of(vec![Ok(vec![0, 0x10, 0, 1])])).await.unwrap_err();
    assert_eq!(e.message, "the build request is too large: 1048577 bytes, the limit is 1048576");
    let e = read_request(body_of(vec![Ok(vec![0, 0]), Err(io::Error::other("cut"))])).await.unwrap_err();
    assert_eq!(e.message, "reading the build request: cut");
}

#[test]
fn names_are_made_relative() {
    let clean = |s: &str| clean_name(Path::new(s)).map(|p| p.map(|p| p.to_string_lossy().into_owned()));
    assert_eq!(clean("/a//b/./c").unwrap().as_deref(), Some("a/b/c"));
    assert_eq!(clean("./").unwrap(), None);
    assert_eq!(clean("/").unwrap(), None);
    assert_eq!(clean("a/../b").unwrap_err().kind(), io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn extract_keeps_modes_and_dir_mtimes_and_drops_fifos() {
    let root = tempfile::tempdir().unwrap();
    let d = Daemon::for_tests(root.path());
    let dir = BuildDir::create(&d.config.root).unwrap();
    let tar = tar_of(&[
        Member::Dir("sub/", 1_000_000_000),
        Member::File("sub/run.sh", b"#!/bin/sh\n", 0o4755),
        Member::Dir("sub/deep/", 1_100_000_000),
        Member::File("sub/deep/f", b"f", 0o600),
        Member::File("/abs", b"abs", 0o644),
        Member::Symlink("link", "sub/run.sh"),
        Member::Hard("hard", "sub/deep/f"),
        Member::Fifo("fifo"),
    ]);
    // Bytes after the end marker are read, and counted.
    let total = tar.len() as u64 + 5;
    let n = extract_into(&dir, body_of(vec![Ok(tar), Ok(b"after".to_vec())])).await.unwrap();
    assert_eq!(n, total);
    let ctx = dir.context();
    let meta = |p: &str| fs::symlink_metadata(ctx.join(p)).unwrap();
    assert_eq!(meta("sub").mtime(), 1_000_000_000);
    assert_eq!(meta("sub/deep").mtime(), 1_100_000_000);
    assert_eq!(meta("sub/run.sh").permissions().mode() & 0o7777, 0o4755);
    assert_eq!(meta("sub/deep/f").permissions().mode() & 0o7777, 0o600);
    assert_eq!(fs::read(ctx.join("abs")).unwrap(), b"abs");
    assert_eq!(fs::read_link(ctx.join("link")).unwrap(), Path::new("sub/run.sh"));
    assert_eq!(meta("hard").ino(), meta("sub/deep/f").ino());
    assert!(fs::symlink_metadata(ctx.join("fifo")).is_err());
}

#[tokio::test]
async fn a_body_error_after_the_end_marker_fails() {
    let root = tempfile::tempdir().unwrap();
    let d = Daemon::for_tests(root.path());
    let dir = BuildDir::create(&d.config.root).unwrap();
    let tar = tar_of(&[Member::File("f", b"x", 0o644)]);
    let body = body_of(vec![Ok(tar), Err(io::Error::other("packing the build context failed: boom"))]);
    let e = extract_into(&dir, body).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Invalid);
    assert_eq!(e.message, "reading the build context: packing the build context failed: boom");
}

#[tokio::test]
async fn a_truncated_tar_fails() {
    let root = tempfile::tempdir().unwrap();
    let d = Daemon::for_tests(root.path());
    let dir = BuildDir::create(&d.config.root).unwrap();
    let mut tar = tar_of(&[Member::File("f", &[7; 4096], 0o644)]);
    tar.truncate(1024);
    let e = extract_into(&dir, body_of(vec![Ok(tar)])).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Invalid);
    assert!(e.message.starts_with("invalid build context: "), "{}", e.message);
}

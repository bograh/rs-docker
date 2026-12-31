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

/// A GNU header of type `kind` with `size` in its size field (base-256 when large).
fn gnu_header(kind: tar::EntryType, path: &str, size: u64) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(kind);
    h.set_path(path).unwrap();
    h.set_mode(0o644);
    h.set_size(size);
    h.set_cksum();
    h
}

#[test]
fn a_huge_long_name_header_is_refused_before_it_is_read() {
    for kind in [tar::EntryType::GNULongName, tar::EntryType::GNULongLink, tar::EntryType::XHeader] {
        let h = gnu_header(kind, "././@LongLink", 64 << 30);
        let mut r = headers::HeaderLimit::new(io::Cursor::new(h.as_bytes().to_vec()));
        let mut buf = [0u8; 512];
        // Not one byte of the header is handed out.
        let e = r.read(&mut buf).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().ends_with("entry of 68719476736 bytes, over the limit of 1048576"), "{e}");
        assert!(r.read(&mut buf).is_err());
    }
}

#[tokio::test]
async fn an_oversized_long_name_fails_the_extraction() {
    let root = tempfile::tempdir().unwrap();
    let d = Daemon::for_tests(root.path());
    let dir = BuildDir::create(&d.config.root).unwrap();
    // Just over the limit, with all its bytes there: without the bound, `tar` reads it whole.
    let size = MAX_EXTENSION + 1;
    let mut tar = gnu_header(tar::EntryType::GNULongName, "././@LongLink", size).as_bytes().to_vec();
    tar.resize(512 + (size as usize).next_multiple_of(512), b'a');
    tar.extend(tar_of(&[Member::File("f", b"x", 0o644)]));
    let e = extract_into(&dir, body_of(vec![Ok(tar)])).await.unwrap_err();
    assert_eq!(e.code, ErrorCode::Invalid);
    assert_eq!(e.message, "invalid build context: a GNU long name entry of 1048577 bytes, over the limit of 1048576");
}

#[tokio::test]
async fn long_names_and_pax_entries_still_unpack() {
    let root = tempfile::tempdir().unwrap();
    let d = Daemon::for_tests(root.path());
    let dir = BuildDir::create(&d.config.root).unwrap();
    let long = format!("{}/{}", "d".repeat(150), "f".repeat(200));
    let link = format!("{}/{}", "l".repeat(150), "t".repeat(200));
    let mut b = tar::Builder::new(Vec::new());
    // GNU `L` and `K` entries.
    let mut h = tar::Header::new_gnu();
    h.set_mode(0o644);
    h.set_size(4);
    b.append_data(&mut h, &long, &b"long"[..]).unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Symlink);
    h.set_size(0);
    b.append_link(&mut h, "sym", &link).unwrap();
    // A PAX `path` record.
    let mut tar = b.into_inner().unwrap();
    tar.truncate(tar.len() - 1024);
    tar.extend(pax_entry("path", &format!("{}/pax", "p".repeat(200))));
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_ustar();
    h.set_mode(0o644);
    h.set_size(3);
    b.append_data(&mut h, "short", &b"pax"[..]).unwrap();
    tar.extend(b.into_inner().unwrap());
    extract_into(&dir, body_of(vec![Ok(tar)])).await.unwrap();
    let ctx = dir.context();
    assert_eq!(fs::read(ctx.join(&long)).unwrap(), b"long");
    assert_eq!(fs::read_link(ctx.join("sym")).unwrap(), Path::new(&link));
    assert_eq!(fs::read(ctx.join(format!("{}/pax", "p".repeat(200)))).unwrap(), b"pax");
}

/// A PAX `x` entry with one record.
fn pax_entry(key: &str, value: &str) -> Vec<u8> {
    let rest = format!(" {key}={value}\n");
    let mut len = rest.len() + 1;
    while format!("{len}{rest}").len() != len {
        len += 1;
    }
    let record = format!("{len}{rest}");
    let mut h = tar::Header::new_ustar();
    h.set_entry_type(tar::EntryType::XHeader);
    h.set_path("PaxHeaders/x").unwrap();
    h.set_mode(0o644);
    h.set_size(record.len() as u64);
    h.set_cksum();
    let mut out = h.as_bytes().to_vec();
    out.extend(record.as_bytes());
    out.resize(out.len().next_multiple_of(512), 0);
    out
}

/// The walk follows a PAX `size` record, as `tar` does: the entry's data here starts with
/// what looks like a huge `L` header, which must be passed through as data.
#[tokio::test]
async fn the_walk_follows_a_pax_size() {
    let root = tempfile::tempdir().unwrap();
    let d = Daemon::for_tests(root.path());
    let dir = BuildDir::create(&d.config.root).unwrap();
    let mut tar = pax_entry("size", "1000");
    let mut h = tar::Header::new_ustar();
    h.set_path("f").unwrap();
    h.set_mode(0o644);
    h.set_size(0);
    h.set_cksum();
    tar.extend(h.as_bytes());
    let mut data = gnu_header(tar::EntryType::GNULongName, "././@LongLink", 64 << 30).as_bytes().to_vec();
    data.resize(1000, b'z');
    tar.extend(&data);
    tar.resize(tar.len() + 24, 0);
    tar.extend([0u8; 1024]);
    extract_into(&dir, body_of(vec![Ok(tar)])).await.unwrap();
    assert_eq!(fs::read(dir.context().join("f")).unwrap(), data);
}

#[test]
fn errors_are_400_only_when_the_archive_caused_them() {
    let os = io::Error::from_raw_os_error;
    for errno in [libc::EEXIST, libc::EISDIR, libc::ENAMETOOLONG, libc::ENOTDIR] {
        assert_eq!(unpack_error(os(errno)).code, ErrorCode::Invalid, "{errno}");
    }
    for errno in [libc::EACCES, libc::EPERM, libc::EIO, libc::EMFILE, libc::ENFILE, libc::ENOSPC, libc::EROFS] {
        assert_eq!(unpack_error(os(errno)).code, ErrorCode::Internal, "{errno}");
    }
    // `tar` wraps an errno error in its own; the errno decides.
    let wrapped = io::Error::new(io::ErrorKind::PermissionDenied, Wrapped(os(libc::EACCES)));
    assert_eq!(unpack_error(wrapped).code, ErrorCode::Internal);
    let wrapped = io::Error::new(io::ErrorKind::AlreadyExists, Wrapped(os(libc::EEXIST)));
    assert_eq!(unpack_error(wrapped).code, ErrorCode::Invalid);
    assert_eq!(unpack_error(io::Error::other("bad header")).code, ErrorCode::Invalid);
    assert_eq!(unpack_error(io::Error::new(io::ErrorKind::InvalidData, "bad")).code, ErrorCode::Invalid);
}

#[derive(Debug)]
struct Wrapped(io::Error);

impl std::fmt::Display for Wrapped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("failed to unpack")
    }
}

impl std::error::Error for Wrapped {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

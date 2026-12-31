use super::*;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

static NO_CANCEL: AtomicBool = AtomicBool::new(false);

/// A build context (`ctx`) and a merged rootfs (`root`), side by side in a temp dir, so a
/// write that escaped either would land in the temp dir.
struct Fx {
    dir: tempfile::TempDir,
    ctx: PathBuf,
    root: PathBuf,
}

fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let ctx = dir.path().join("ctx");
    let root = dir.path().join("root");
    fs::create_dir_all(&ctx).unwrap();
    fs::create_dir_all(&root).unwrap();
    Fx { dir, ctx, root }
}

const OPTS: CopyOpts = CopyOpts { owner: Owner::ROOT, chmod: None, xattrs: false };

fn copy(f: &Fx, src: &str, target: Target, opts: &CopyOpts) -> io::Result<Vec<String>> {
    let (s, d) = (open_root(&f.ctx).unwrap(), open_root(&f.root).unwrap());
    let mut warnings = Vec::new();
    copy_into(s.as_fd(), src, d.as_fd(), &target, opts, &AtomicBool::new(false), &mut |w| warnings.push(w))?;
    Ok(warnings)
}

fn file(p: &str) -> Target {
    Target::File(p.to_string())
}

fn contents(p: &str) -> Target {
    Target::DirContents(p.to_string())
}

fn set_mtime(path: &Path, secs: u64) {
    File::open(path).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
}

fn meta(path: &Path) -> fs::Metadata {
    fs::symlink_metadata(path).unwrap()
}

fn mode(path: &Path) -> u32 {
    meta(path).permissions().mode() & 0o7777
}

fn mkfifo(path: &Path) {
    let c = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `c` is a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o640) }, 0);
}

/// Names in the temp dir besides `ctx` and `root`: anything that escaped.
fn escaped(f: &Fx) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(f.dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "ctx" && n != "root")
        .collect();
    names.sort();
    names
}

// --- Escapes ---

#[test]
fn destination_symlinks_resolve_inside_the_root() {
    let f = fx();
    fs::write(f.ctx.join("a"), b"A").unwrap();
    symlink("/", f.root.join("x")).unwrap();
    symlink("../..", f.root.join("rel")).unwrap();
    copy(&f, "a", file("/x/out1"), &OPTS).unwrap();
    copy(&f, "a", file("/rel/out2"), &OPTS).unwrap();
    // Missing parents behind an escaping symlink are created inside the root too.
    copy(&f, "a", file("/rel/../x/new/out3"), &OPTS).unwrap();
    assert_eq!(fs::read(f.root.join("out1")).unwrap(), b"A");
    assert_eq!(fs::read(f.root.join("out2")).unwrap(), b"A");
    assert_eq!(fs::read(f.root.join("new/out3")).unwrap(), b"A");
    assert!(escaped(&f).is_empty(), "{:?}", escaped(&f));
}

#[test]
fn a_context_symlink_to_the_host_copies_nothing() {
    let f = fx();
    symlink("/etc/hostname", f.ctx.join("link")).unwrap();
    symlink("../../../../../../etc/hostname", f.ctx.join("rel")).unwrap();
    let s = open_root(&f.ctx).unwrap();
    assert!(glob(s.as_fd(), "link", &NO_CANCEL).unwrap().is_empty());
    assert!(glob(s.as_fd(), "rel", &NO_CANCEL).unwrap().is_empty());
    assert!(copy(&f, "link", file("/out"), &OPTS).is_err());
    assert!(copy(&f, "rel", file("/out"), &OPTS).is_err());
    assert!(!f.root.join("out").exists());
}

/// A tar entry with a raw name (the tar crate's `set_path` refuses `..` and absolute ones).
fn raw_entry(b: &mut tar::Builder<Vec<u8>>, name: &[u8], kind: tar::EntryType, link: Option<&str>, data: &[u8]) {
    let mut h = tar::Header::new_old();
    h.as_old_mut().name[..name.len()].copy_from_slice(name);
    h.set_entry_type(kind);
    h.set_mode(0o644);
    h.set_size(data.len() as u64);
    if let Some(l) = link {
        h.set_link_name(l).unwrap();
    }
    h.set_cksum();
    b.append(&h, data).unwrap();
}

/// Name, type, link target and data of a raw entry.
type RawEntry<'a> = (&'a [u8], tar::EntryType, Option<&'a str>, &'a [u8]);

fn tar_of(entries: &[RawEntry<'_>]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (name, kind, link, data) in entries {
        raw_entry(&mut b, name, *kind, *link, data);
    }
    b.into_inner().unwrap()
}

fn extract_to(f: &Fx, tar: &[u8], dest: &str) -> io::Result<()> {
    let d = open_root(&f.root).unwrap();
    extract(tar, d.as_fd(), dest, None, &AtomicBool::new(false))
}

#[test]
fn extract_refuses_escapes() {
    use tar::EntryType as E;
    let f = fx();
    let e = extract_to(&f, &tar_of(&[(b"../x", E::Regular, None, b"x")]), "/d").unwrap_err();
    assert!(e.to_string().contains(".."), "{e}");
    let e = extract_to(&f, &tar_of(&[(b"/abs", E::Regular, None, b"x")]), "/d").unwrap_err();
    assert!(e.to_string().contains("absolute"), "{e}");
    let e = extract_to(&f, &tar_of(&[(b"l", E::Link, Some("../../x"), b"")]), "/d").unwrap_err();
    assert!(e.to_string().contains(".."), "{e}");

    // A symlink to `/`, then a write through it: lands in the root's /etc.
    let tar = tar_of(&[(b"a", E::Symlink, Some("/"), b""), (b"a/etc/x", E::Regular, None, b"in")]);
    extract_to(&f, &tar, "/d").unwrap();
    assert_eq!(fs::read(f.root.join("etc/x")).unwrap(), b"in");
    assert_eq!(fs::read_link(f.root.join("d/a")).unwrap(), Path::new("/"));
    assert!(escaped(&f).is_empty(), "{:?}", escaped(&f));
}

#[test]
fn extract_keeps_modes_times_links_and_skips_devices() {
    let f = fx();
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Directory);
    h.set_mode(0o750);
    h.set_mtime(1_000_000);
    h.set_size(0);
    b.append_data(&mut h, "dir/", &b""[..]).unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_mode(0o4711);
    h.set_mtime(2_000_000);
    h.set_size(2);
    b.append_data(&mut h, "dir/f", &b"hi"[..]).unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Link);
    h.set_size(0);
    b.append_link(&mut h, "dir/g", "dir/f").unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Char);
    h.set_size(0);
    b.append_data(&mut h, "null", &b""[..]).unwrap();
    let mut h = tar::Header::new_gnu();
    h.set_mode(0o644);
    h.set_size(1);
    b.append_data(&mut h, ".wh.x", &b"w"[..]).unwrap();
    let tar = b.into_inner().unwrap();

    extract_to(&f, &tar, "/opt/").unwrap();
    let r = &f.root;
    assert_eq!(fs::read(r.join("opt/dir/f")).unwrap(), b"hi");
    assert_eq!(mode(&r.join("opt/dir/f")), 0o4711);
    assert_eq!(meta(&r.join("opt/dir/f")).mtime(), 2_000_000);
    assert_eq!(mode(&r.join("opt/dir")), 0o750);
    assert_eq!(meta(&r.join("opt/dir")).mtime(), 1_000_000);
    assert_eq!(meta(&r.join("opt/dir/g")).ino(), meta(&r.join("opt/dir/f")).ino());
    assert!(!r.join("opt/null").exists());
    assert_eq!(fs::read(r.join("opt/.wh.x")).unwrap(), b"w");
}

// --- Copying ---

#[test]
fn files_to_files_into_dirs_and_merged_dirs() {
    let f = fx();
    fs::write(f.ctx.join("a"), b"A").unwrap();
    fs::create_dir_all(f.ctx.join("src/sub")).unwrap();
    fs::write(f.ctx.join("src/one"), b"1").unwrap();
    fs::write(f.ctx.join("src/sub/two"), b"2").unwrap();
    fs::create_dir_all(f.root.join("dest/sub")).unwrap();
    fs::write(f.root.join("dest/old"), b"old").unwrap();
    fs::write(f.root.join("dest/one"), b"replaced").unwrap();
    fs::set_permissions(f.root.join("dest"), fs::Permissions::from_mode(0o711)).unwrap();
    fs::set_permissions(f.root.join("dest/sub"), fs::Permissions::from_mode(0o701)).unwrap();

    copy(&f, "a", file("/renamed"), &OPTS).unwrap();
    copy(&f, "a", file("/deep/er/a"), &OPTS).unwrap();
    copy(&f, "src", contents("/dest"), &OPTS).unwrap();
    // Twice: an existing file is replaced.
    copy(&f, "a", file("/renamed"), &OPTS).unwrap();

    let r = &f.root;
    assert_eq!(fs::read(r.join("renamed")).unwrap(), b"A");
    assert_eq!(fs::read(r.join("deep/er/a")).unwrap(), b"A");
    assert_eq!(mode(&r.join("deep/er")), 0o755);
    assert_eq!(fs::read(r.join("dest/one")).unwrap(), b"1");
    assert_eq!(fs::read(r.join("dest/sub/two")).unwrap(), b"2");
    assert_eq!(fs::read(r.join("dest/old")).unwrap(), b"old");
    // Existing directories keep their modes.
    assert_eq!(mode(&r.join("dest")), 0o711);
    assert_eq!(mode(&r.join("dest/sub")), 0o701);
}

#[test]
fn exact_modes_times_and_chmod_whatever_the_umask() {
    let f = fx();
    fs::create_dir_all(f.ctx.join("d/sub")).unwrap();
    fs::write(f.ctx.join("d/x"), b"x").unwrap();
    fs::set_permissions(f.ctx.join("d/x"), fs::Permissions::from_mode(0o2755)).unwrap();
    fs::set_permissions(f.ctx.join("d/sub"), fs::Permissions::from_mode(0o775)).unwrap();
    symlink("x", f.ctx.join("d/l")).unwrap();
    set_mtime(&f.ctx.join("d/x"), 1_111_111);
    set_mtime(&f.ctx.join("d/sub"), 2_222_222);

    // umask is per process, unless the thread unshares its fs attributes.
    let root = f.root.clone();
    let ctx = f.ctx.clone();
    std::thread::spawn(move || {
        // SAFETY: unshare(CLONE_FS) only affects this thread's cwd, root and umask.
        assert_eq!(unsafe { libc::unshare(libc::CLONE_FS) }, 0);
        // SAFETY: umask has no preconditions.
        unsafe { libc::umask(0o077) };
        let f = Fx { dir: tempfile::tempdir().unwrap(), ctx, root };
        copy(&f, "d", contents("/out"), &OPTS).unwrap();
        copy(&f, "d/x", file("/new/parent/chmodded"), &CopyOpts { chmod: Some(0o604), ..OPTS }).unwrap();
        std::mem::forget(f.dir);
    })
    .join()
    .unwrap();

    let r = &f.root;
    assert_eq!(mode(&r.join("out")), 0o755);
    assert_eq!(mode(&r.join("out/x")), 0o2755);
    assert_eq!(meta(&r.join("out/x")).mtime(), 1_111_111);
    assert_eq!(mode(&r.join("out/sub")), 0o775);
    assert_eq!(meta(&r.join("out/sub")).mtime(), 2_222_222);
    assert_eq!(fs::read_link(r.join("out/l")).unwrap(), Path::new("x"));
    assert_eq!(mode(&r.join("new")), 0o755);
    assert_eq!(mode(&r.join("new/parent")), 0o755);
    assert_eq!(mode(&r.join("new/parent/chmodded")), 0o604);
    if is_root() {
        assert_eq!((meta(&r.join("out/x")).uid(), meta(&r.join("out/x")).gid()), (0, 0));
        let o = CopyOpts { owner: Owner { uid: 1234, gid: 5678 }, ..OPTS };
        copy(&f, "d", contents("/owned"), &o).unwrap();
        for p in ["owned", "owned/x", "owned/sub", "owned/l"] {
            assert_eq!((meta(&r.join(p)).uid(), meta(&r.join(p)).gid()), (1234, 5678), "{p}");
        }
    }
}

#[test]
fn hard_links_stay_links() {
    let f = fx();
    fs::create_dir_all(f.ctx.join("d/sub")).unwrap();
    fs::write(f.ctx.join("d/a"), b"shared").unwrap();
    fs::hard_link(f.ctx.join("d/a"), f.ctx.join("d/sub/b")).unwrap();
    fs::create_dir_all(f.root.join("dst")).unwrap();
    copy(&f, "d", contents("/dst"), &OPTS).unwrap();
    let (a, b) = (meta(&f.root.join("dst/a")), meta(&f.root.join("dst/sub/b")));
    assert_eq!((a.ino(), a.nlink()), (b.ino(), 2));
    assert_eq!(fs::read(f.root.join("dst/sub/b")).unwrap(), b"shared");
}

#[test]
fn sparse_files_keep_their_holes() {
    const SIZE: u64 = 64 << 20;
    let f = fx();
    let path = f.ctx.join("sparse");
    let out = File::create(&path).unwrap();
    out.set_len(SIZE).unwrap();
    out.write_all_at(b"head", 0).unwrap();
    out.write_all_at(b"tail", SIZE - 4).unwrap();
    drop(out);
    copy(&f, "sparse", file("/sparse"), &OPTS).unwrap();
    let copy = f.root.join("sparse");
    let data = fs::read(&copy).unwrap();
    assert_eq!(data.len() as u64, SIZE);
    assert_eq!(&data[..4], b"head");
    assert_eq!(&data[SIZE as usize - 4..], b"tail");
    if meta(&path).blocks() * 512 < 1 << 20 {
        assert!(meta(&copy).blocks() * 512 < 1 << 20, "{} blocks", meta(&copy).blocks());
    }
}

#[test]
fn type_clashes_give_dockers_errors() {
    let f = fx();
    fs::create_dir_all(f.ctx.join("d")).unwrap();
    fs::write(f.ctx.join("d/sub"), b"x").unwrap();
    fs::write(f.root.join("file"), b"x").unwrap();
    fs::create_dir_all(f.root.join("dir/sub")).unwrap();
    let e = copy(&f, "d", contents("/file"), &OPTS).unwrap_err();
    assert_eq!(e.to_string(), "cannot overwrite non-directory /file with directory");
    let e = copy(&f, "d", contents("/dir"), &OPTS).unwrap_err();
    assert_eq!(e.to_string(), "cannot overwrite directory /dir/sub with non-directory");
    let e = copy(&f, "d/sub", file("/dir"), &OPTS).unwrap_err();
    assert_eq!(e.to_string(), "cannot overwrite directory /dir with non-directory");
}

#[test]
fn fifos_are_copied_and_sockets_skipped() {
    let f = fx();
    fs::create_dir_all(f.ctx.join("d")).unwrap();
    mkfifo(&f.ctx.join("d/fifo"));
    let _sock = std::os::unix::net::UnixListener::bind(f.ctx.join("d/sock")).unwrap();
    let warnings = copy(&f, "d", contents("/out"), &OPTS).unwrap();
    let ft = meta(&f.root.join("out/fifo")).file_type();
    assert!(std::os::unix::fs::FileTypeExt::is_fifo(&ft));
    assert_eq!(mode(&f.root.join("out/fifo")), 0o640);
    assert!(!f.root.join("out/sock").exists());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("d/sock"), "{warnings:?}");
    // A top-level FIFO and socket too.
    copy(&f, "d/fifo", file("/f2"), &OPTS).unwrap();
    assert!(std::os::unix::fs::FileTypeExt::is_fifo(&meta(&f.root.join("f2")).file_type()));
    assert_eq!(copy(&f, "d/sock", file("/s2"), &OPTS).unwrap().len(), 1);
}

#[test]
fn a_cancelled_copy_is_interrupted() {
    let f = fx();
    fs::create_dir_all(f.ctx.join("d")).unwrap();
    fs::write(f.ctx.join("d/a"), b"a").unwrap();
    let (s, d) = (open_root(&f.ctx).unwrap(), open_root(&f.root).unwrap());
    let cancel = AtomicBool::new(true);
    let e = copy_into(s.as_fd(), "d", d.as_fd(), &contents("/o"), &OPTS, &cancel, &mut |_| {}).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
    let e = extract(&tar_of(&[(b"a", tar::EntryType::Regular, None, b"a")])[..], d.as_fd(), "/x", None, &cancel)
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::Interrupted);
}

// --- glob, sniff_archive, read_in_root ---

#[test]
fn glob_matches_in_sorted_order() {
    let f = fx();
    for p in ["b.txt", "a.txt", "c.md", "dir/x.c", "dir/a.c", "dir/y.h", "dir/sub/z.c"] {
        let p = f.ctx.join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"x").unwrap();
    }
    fs::create_dir_all(f.ctx.join("d.txt")).unwrap();
    let s = open_root(&f.ctx).unwrap();
    let paths = |pat: &str| {
        glob(s.as_fd(), pat, &NO_CANCEL).unwrap().into_iter().map(|m| (m.path, m.is_dir)).collect::<Vec<_>>()
    };
    assert_eq!(
        paths("*.txt"),
        [("a.txt".into(), false), ("b.txt".into(), false), ("d.txt".into(), true)] as [(String, bool); 3]
    );
    assert_eq!(paths("dir/*.c"), [("dir/a.c".into(), false), ("dir/x.c".into(), false)] as [(String, bool); 2]);
    assert!(paths("nope/*.c").is_empty());
    assert!(paths("*.rs").is_empty());
    assert_eq!(paths("dir"), [("dir".into(), true)] as [(String, bool); 1]);
    assert_eq!(paths(""), [("".into(), true)] as [(String, bool); 1]);
    assert!(paths("missing").is_empty());
    assert_eq!(glob(s.as_fd(), "[", &NO_CANCEL).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    let cancel = AtomicBool::new(true);
    assert_eq!(glob(s.as_fd(), "dir/*.c", &cancel).unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(glob(s.as_fd(), "dir", &cancel).unwrap_err().kind(), io::ErrorKind::Interrupted);
}

fn sniff(f: &Fx, name: &str, bytes: &[u8]) -> Archive {
    let p = f.ctx.join(name);
    fs::write(&p, bytes).unwrap();
    sniff_archive(&File::open(p).unwrap()).unwrap()
}

#[test]
fn archives_are_sniffed_by_content() {
    let f = fx();
    let tar = tar_of(&[(b"hello", tar::EntryType::Regular, None, b"hi")]);
    let gz = |b: &[u8]| {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(b).unwrap();
        e.finish().unwrap()
    };
    assert_eq!(sniff(&f, "t.tar", &tar), Archive::Tar);
    assert_eq!(sniff(&f, "t.tgz", &gz(&tar)), Archive::Tar);
    assert_eq!(sniff(&f, "t.zst", &zstd::encode_all(&tar[..], 3).unwrap()), Archive::Tar);
    assert_eq!(sniff(&f, "x.gz", &gz(&[b'x'; 2000])), Archive::NotArchive);
    assert_eq!(sniff(&f, "x.bz2", b"BZh91AY&SY..."), Archive::Unsupported(UNSUPPORTED_COMPRESSION));
    assert_eq!(
        sniff(&f, "x.xz", &[0xfd, b'7', b'z', b'X', b'Z', 0, 1, 2]),
        Archive::Unsupported(UNSUPPORTED_COMPRESSION)
    );
    assert_eq!(sniff(&f, "t.txt", b"just some text\n"), Archive::NotArchive);
    assert_eq!(sniff(&f, "zeros", &[0u8; 1024]), Archive::NotArchive);
    assert_eq!(sniff(&f, "empty", b""), Archive::NotArchive);
    // glob marks archives.
    let s = open_root(&f.ctx).unwrap();
    assert!(glob(s.as_fd(), "t.tgz", &NO_CANCEL).unwrap()[0].archive);
    assert!(!glob(s.as_fd(), "t.txt", &NO_CANCEL).unwrap()[0].archive);
}

#[test]
fn read_in_root_refuses_fifos_and_big_files() {
    let f = fx();
    fs::create_dir_all(f.root.join("etc/passwd.d")).unwrap();
    fs::write(f.root.join("etc/passwd.d/real"), tug_runtime::testing::PASSWD).unwrap();
    symlink("/etc/passwd.d/real", f.root.join("etc/passwd")).unwrap();
    mkfifo(&f.root.join("etc/group"));
    fs::write(f.root.join("big"), vec![b'x'; 101]).unwrap();
    let r = open_root(&f.root).unwrap();
    let passwd = read_in_root(r.as_fd(), "/etc/passwd", 1 << 20).unwrap().unwrap();
    assert_eq!(passwd, tug_runtime::testing::PASSWD.as_bytes());
    // Returns at once: a blocking open would hang the test.
    let e = read_in_root(r.as_fd(), "/etc/group", 1 << 20).unwrap_err();
    assert!(e.to_string().contains("not a regular file"), "{e}");
    assert!(read_in_root(r.as_fd(), "/big", 100).unwrap_err().to_string().contains("larger than 100"));
    assert_eq!(read_in_root(r.as_fd(), "/big", 101).unwrap().unwrap().len(), 101);
    assert_eq!(read_in_root(r.as_fd(), "/nope", 100).unwrap(), None);
    assert_eq!(read_in_root(r.as_fd(), "/big/under", 100).unwrap(), None);
}

#[test]
fn stat_in_root_follows_only_when_asked() {
    let f = fx();
    fs::create_dir_all(f.root.join("real")).unwrap();
    symlink("/real", f.root.join("link")).unwrap();
    symlink("/nowhere", f.root.join("dangling")).unwrap();
    let r = open_root(&f.root).unwrap();
    let ty = |p: &str, follow: bool| stat_in_root(r.as_fd(), p, follow).unwrap().map(|st| file_type(&st));
    assert_eq!(ty("/link", true), Some(libc::S_IFDIR));
    assert_eq!(ty("/link", false), Some(libc::S_IFLNK));
    assert_eq!(ty("/dangling", true), None);
    assert_eq!(ty("/dangling", false), Some(libc::S_IFLNK));
    assert_eq!(ty("/", false), Some(libc::S_IFDIR));
    assert_eq!(ty("/link/../real", true), Some(libc::S_IFDIR));
}

// --- --chown and --chmod ---

#[test]
fn chown_specs() {
    let (p, g) = (Some(tug_runtime::testing::PASSWD), Some(tug_runtime::testing::GROUP));
    let o = |uid, gid| Ok(Owner { uid, gid });
    assert_eq!(parse_chown("1234", None, None), o(1234, 1234));
    assert_eq!(parse_chown("1234:55", None, None), o(1234, 55));
    assert_eq!(parse_chown("app", p, g), o(1000, 1000));
    assert_eq!(parse_chown("app:extra", p, g), o(1000, 2000));
    assert_eq!(parse_chown("ghost:0", p, g), o(4242, 0));
    assert_eq!(parse_chown("7:extra", p, g), o(7, 2000));
    // `root` has a group of its name; a user without one doesn't.
    assert_eq!(
        parse_chown("root", p, Some("other:x:9:\n")).unwrap_err(),
        "unable to find group root: no matching entries in group file"
    );
    assert_eq!(
        parse_chown("nobody", p, g).unwrap_err(),
        "unable to find user nobody: no matching entries in passwd file"
    );
    assert_eq!(
        parse_chown("app:nogroup", p, g).unwrap_err(),
        "unable to find group nogroup: no matching entries in group file"
    );
    assert_eq!(
        parse_chown("app", None, None).unwrap_err(),
        "unable to find user app: no matching entries in passwd file"
    );
    assert!(parse_chown("", p, g).is_err());
    assert!(parse_chown("4294967295", p, g).is_err());
}

#[test]
fn chmod_specs() {
    assert_eq!(parse_chmod("755"), Ok(0o755));
    assert_eq!(parse_chmod("0644"), Ok(0o644));
    assert_eq!(parse_chmod("4755"), Ok(0o4755));
    for bad in ["u+x", "8", "", "17777", "-1", "0o755"] {
        assert_eq!(parse_chmod(bad), Err("invalid --chmod value".to_string()), "{bad}");
    }
}

// --- mkdir_all and ensure_runtime_paths ---

#[test]
fn mkdir_all_creates_only_missing_dirs() {
    let f = fx();
    fs::create_dir_all(f.root.join("a")).unwrap();
    fs::set_permissions(f.root.join("a"), fs::Permissions::from_mode(0o700)).unwrap();
    symlink("/a", f.root.join("l")).unwrap();
    let r = open_root(&f.root).unwrap();
    mkdir_all(r.as_fd(), "/l/b/c", 0o751, Owner::ROOT).unwrap();
    assert_eq!(mode(&f.root.join("a")), 0o700);
    assert_eq!(mode(&f.root.join("a/b")), 0o751);
    assert_eq!(mode(&f.root.join("a/b/c")), 0o751);
    fs::write(f.root.join("file"), b"").unwrap();
    let e = mkdir_all(r.as_fd(), "/file/x", 0o755, Owner::ROOT).unwrap_err();
    assert_eq!(e.to_string(), "cannot overwrite non-directory /file with directory");
}

#[test]
fn runtime_paths_are_made_without_changing_what_exists() {
    let f = fx();
    let r = &f.root;
    fs::create_dir_all(r.join("etc")).unwrap();
    fs::write(r.join("etc/hosts"), b"mine").unwrap();
    symlink("/nowhere", r.join("etc/resolv.conf")).unwrap();
    set_mtime(&r.join("etc"), 1_000_000);
    let root = open_root(r).unwrap();
    let paths = [
        ("/proc", true),
        ("/dev", true),
        ("/etc/hostname", false),
        ("/etc/hosts", false),
        ("/etc/resolv.conf", false),
        ("/work/dir", true),
    ];
    ensure_runtime_paths(root.as_fd(), &paths).unwrap();
    assert!(meta(&r.join("proc")).is_dir());
    assert_eq!(mode(&r.join("dev")), 0o755);
    assert!(meta(&r.join("etc/hostname")).is_file());
    assert_eq!(mode(&r.join("etc/hostname")), 0o644);
    assert_eq!(fs::read(r.join("etc/hosts")).unwrap(), b"mine");
    assert_eq!(fs::read_link(r.join("etc/resolv.conf")).unwrap(), Path::new("/nowhere"));
    assert_eq!(mode(&r.join("work")), 0o755);
    assert!(meta(&r.join("work/dir")).is_dir());
    // /etc got a new entry but kept its mtime.
    assert_eq!(meta(&r.join("etc")).mtime(), 1_000_000);
    // Idempotent.
    ensure_runtime_paths(root.as_fd(), &paths).unwrap();
}

#[test]
fn xattrs_are_copied_only_when_asked() {
    let f = fx();
    fs::write(f.ctx.join("a"), b"a").unwrap();
    let c = CString::new(f.ctx.join("a").as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `c` and the name are NUL-terminated and the value is readable for 1 byte.
    let r = unsafe { libc::setxattr(c.as_ptr(), c"user.test".as_ptr(), b"v".as_ptr().cast(), 1, 0) };
    if r != 0 {
        // The filesystem has no user xattrs (tmpfs before 6.6, for one).
        return;
    }
    copy(&f, "a", file("/plain"), &OPTS).unwrap();
    copy(&f, "a", file("/with"), &CopyOpts { xattrs: true, ..OPTS }).unwrap();
    let get = |p: &str| {
        let c = CString::new(f.root.join(p).as_os_str().as_encoded_bytes()).unwrap();
        let mut buf = [0u8; 8];
        // SAFETY: `c` and the name are NUL-terminated and `buf` writable for its length.
        unsafe { libc::getxattr(c.as_ptr(), c"user.test".as_ptr(), buf.as_mut_ptr().cast(), buf.len()) }
    };
    assert_eq!(get("plain"), -1);
    assert_eq!(get("with"), 1);
}

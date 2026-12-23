use anyhow::{Context, Result, ensure};
use std::fs::{File, Metadata};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};

#[derive(Eq, PartialEq)]
pub(super) struct Stamp(u64, u64, i64, i64, pub(super) u64);

pub(super) fn stamp(meta: &Metadata) -> Stamp {
    Stamp(
        meta.dev(),
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec(),
        meta.len(),
    )
}

pub(super) fn check_file(home: &Path, path: &Path, uid: u32, executable: bool) -> Result<Stamp> {
    let relative = path.strip_prefix(home)?;
    let parent = path.parent().context("missing profile")?;
    let mut dir = home.to_path_buf();
    for component in relative.components() {
        ensure!(matches!(component, Component::Normal(_)), "unsafe path");
        let meta = dir.symlink_metadata()?;
        let forbidden = if dir == parent { 0o077 } else { 0o022 };
        ensure!(
            meta.is_dir() && meta.uid() == uid && meta.mode() & forbidden == 0,
            "unsafe directory"
        );
        dir.push(component);
    }
    let file = path.symlink_metadata()?;
    ensure!(
        file.is_file() && file.nlink() == 1 && file.uid() == uid,
        "unsafe file"
    );
    if executable {
        ensure!(file.mode() & 0o6122 == 0o100, "unsafe helper");
    } else {
        ensure!(file.mode() & 0o077 == 0, "unsafe machine configuration");
    }
    Ok(stamp(&file))
}

pub(crate) fn read_private(home: &Path, path: &Path, limit: u64) -> Result<Vec<u8>> {
    let uid = home.metadata()?.uid();
    let expected = check_file(home, path, uid, false)?;
    let mut file = File::open(path)?;
    ensure!(
        stamp(&file.metadata()?) == expected && expected.4 <= limit,
        "unsafe private file"
    );
    let mut data = Vec::new();
    Read::by_ref(&mut file)
        .take(limit + 1)
        .read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 == expected.4 && stamp(&file.metadata()?) == expected,
        "file changed"
    );
    Ok(data)
}

pub(crate) fn check_helper(home: &Path, path: &Path) -> Result<()> {
    check_file(home, path, home.metadata()?.uid(), true).map(drop)
}

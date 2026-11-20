use std::collections::{BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use rustix::fs::OFlags;

use super::super::test_task::TestTask;

const HEADER: usize = 110;
const USER: u32 = 65534;
const TRAILER: &str = "TRAILER!!!";

fn align(n: u64) -> u64 {
    (4 - n % 4) % 4
}

/// Accept one ordinary root filesystem archive. Reserved entries in the second
/// archive belong exclusively to the application, including the guest's PID 1.
pub(super) fn validate_base(file: &mut File, active: &impl Fn() -> bool) -> Result<()> {
    let length = file.metadata()?.len();
    let mut entries = HashMap::new();
    loop {
        ensure!(active(), "测试准备已取消");
        let mut header = [0; HEADER];
        file.read_exact(&mut header)
            .context("基础环境的 newc 头不完整")?;
        ensure!(
            &header[..6] == b"070701",
            "基础环境必须是未压缩的 newc 根文件系统"
        );
        let field = |n: usize| -> Result<u32> {
            let s = std::str::from_utf8(&header[6 + n * 8..14 + n * 8])?;
            ensure!(s.bytes().all(|b| b.is_ascii_hexdigit()), "newc 字段无效");
            Ok(u32::from_str_radix(s, 16)?)
        };
        let size = u64::from(field(6)?);
        let namesize = field(11)? as usize;
        ensure!((2..=4096).contains(&namesize), "基础环境内的路径长度无效");
        let mut name = vec![0; namesize];
        file.read_exact(&mut name)?;
        ensure!(
            name.pop() == Some(0) && !name.contains(&0),
            "基础环境内的路径无效"
        );
        let name = std::str::from_utf8(&name)?;
        let data = file.stream_position()? + align((HEADER + namesize) as u64);
        let next = data + size + align(size);
        ensure!(next <= length, "基础环境内容不完整");
        file.seek(SeekFrom::Start(next))?;
        if name == TRAILER {
            ensure!(
                size == 0 && length - next <= 64 * 1024,
                "基础环境只能包含一个根文件系统"
            );
            let mut padding = Vec::new();
            file.read_to_end(&mut padding)?;
            ensure!(padding.iter().all(|b| *b == 0), "基础环境尾部含有其他归档");
            break;
        }
        let mode = field(1)? & 0o170000;
        ensure!(
            matches!(mode, 0o040000 | 0o100000 | 0o120000),
            "基础环境含有特殊文件"
        );
        if name == "." {
            ensure!(mode == 0o040000 && size == 0, "基础环境根目录无效");
            continue;
        }
        ensure!(
            name.split('/').all(|p| !matches!(p, "" | "." | ".."))
                && !name.chars().any(char::is_control),
            "基础环境含有非规范路径"
        );
        ensure!(
            !matches!(name.split('/').next(), Some("blazar-input" | "init")),
            "基础环境占用了 Blazar 的引导或工作区路径"
        );
        ensure!(
            entries.len() < 131072 && entries.insert(name.to_owned(), mode).is_none(),
            "基础环境条目重复或过多"
        );
    }
    for name in entries.keys() {
        for (i, _) in name.match_indices('/') {
            ensure!(
                entries.get(&name[..i]) == Some(&0o040000),
                "基础环境的父路径不是已登记的普通目录"
            );
        }
    }
    Ok(())
}

struct Newc<'a> {
    file: &'a mut File,
    inode: u32,
}

impl Newc<'_> {
    fn entry(&mut self, name: &str, mode: u32, uid: u32, bytes: &[u8]) -> Result<()> {
        let fields = [
            self.inode,
            mode,
            uid,
            uid,
            1,
            0,
            u32::try_from(bytes.len())?,
            0,
            0,
            0,
            0,
            u32::try_from(name.len() + 1)?,
            0,
        ];
        self.file.write_all(b"070701")?;
        for field in fields {
            write!(self.file, "{field:08x}")?;
        }
        self.file.write_all(name.as_bytes())?;
        self.file.write_all(&[0])?;
        self.pad()?;
        self.file.write_all(bytes)?;
        self.pad()?;
        self.inode += 1;
        Ok(())
    }
    fn pad(&mut self) -> Result<()> {
        let n = align(self.file.stream_position()?);
        Ok(self.file.write_all(&[0; 3][..n as usize])?)
    }
}

pub(super) fn append(
    base: &Path,
    init: &Path,
    input: &super::Input,
    task: &TestTask,
    nonce: &str,
    mut originals: Option<&mut super::changes::Originals>,
    active: impl Fn() -> bool,
) -> Result<()> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(OFlags::NOFOLLOW.bits() as i32)
        .open(base)?;
    validate_base(&mut file, &active)?;
    let mut archive = Newc {
        file: &mut file,
        inode: 1,
    };
    archive.pad()?;
    let binary = OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(init)?;
    let info = binary.metadata()?;
    ensure!(
        info.is_file() && info.len() <= 32 * 1024 * 1024,
        "应用中的虚拟机引导程序无效"
    );
    let mut elf = Vec::new();
    binary.take(32 * 1024 * 1024 + 1).read_to_end(&mut elf)?;
    ensure!(
        elf.len() as u64 == info.len()
            && elf.starts_with(b"\x7fELF\x02\x01")
            && elf.get(18..20) == Some(&[183, 0]),
        "虚拟机引导程序须为 arm64 Linux ELF"
    );
    archive.entry("init", 0o100755, 0, &elf)?;
    archive.entry("blazar-input", 0o040711, 0, &[])?;
    let mut descriptor = serde_json::json!({"argv":task.argv,"nonce":nonce});
    if originals.is_some() {
        descriptor["review_files"] = serde_json::json!(task.files);
    }
    archive.entry(
        "blazar-input/task.json",
        0o100600,
        0,
        &serde_json::to_vec(&descriptor)?,
    )?;
    archive.entry("blazar-input/work", 0o040700, USER, &[])?;
    let mut dirs = BTreeSet::<PathBuf>::new();
    let check = || {
        ensure!(active(), "测试准备已取消");
        Ok(())
    };
    input.visit(task, &check, |name, bytes, executable| {
        if let Some(originals) = originals.as_deref_mut() {
            originals.record(name, bytes);
        }
        let mut dir = PathBuf::new();
        let parts = Path::new(name).parent().context("测试文件名无效")?;
        for part in parts {
            dir.push(part);
            if dirs.insert(dir.clone()) {
                archive.entry(
                    &format!("blazar-input/work/{}", dir.display()),
                    0o040700,
                    USER,
                    &[],
                )?;
            }
        }
        let mode = if executable { 0o100700 } else { 0o100600 };
        archive.entry(&format!("blazar-input/work/{name}"), mode, USER, bytes)
    })?;
    archive.entry(TRAILER, 0, 0, &[])?;
    archive.file.flush()?;
    Ok(())
}

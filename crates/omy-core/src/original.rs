//! 处置原件之前的把关：确认原件里的**每一样东西**都能从密文里拿回来。
//!
//! # 为什么放在 core
//!
//! CLI 与 GUI 都提供「加密后删除原件 / 移到回收站」。各写一份校验的后果已经
//! 发生过：CLI 会解密比对，GUI 只看头部能不能打开；CLI 的比对又只查「包里有
//! 的」，不查「原目录里有、包里没有的」。两边都会把没加密进去的文件一起删掉。
//! 删原件是不可逆的，这个判断只能有一处实现。
//!
//! # 判据
//!
//! 以**原件**为准往密文方向查，而不是反过来：
//!
//! - 原目录里的每个条目都必须在密文里。跳过的（读不出来、存不下的链接、
//!   设备文件）和打包期间新增的，都会在这里被发现；
//! - 内容逐字节一致。打包期间被改写的文件会在这里被发现；
//! - 密文整个解开一遍，块认证与内容哈希都要过。
//!
//! 有任何一项不满足就不该动原件。校验全程流式，也不会把明文写到磁盘上。

use crate::container::EntryKind;
use crate::crypto::{CipherId, Kek};
use crate::error::Result;
use crate::pack::walk_dir;
use crate::source::{LocalFileSource, decrypt_to_sink};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// 为什么某个条目让原件不能被处置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemKind {
    /// 原件里有，密文里没有。删掉原件它就没了。
    NotEncrypted,
    /// 密文里有同名条目，但内容或类型与原件当前的不一致。
    Differs,
}

/// 一个让原件不能被处置的条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// 相对原件根的路径；单文件时为空串。
    pub path: String,
    /// 原因。
    pub kind: ProblemKind,
}

impl Problem {
    fn new(comps: &[String], kind: ProblemKind) -> Self {
        Self { path: comps.join("/"), kind }
    }
}

/// `output` 是否落在目录 `input` 里面。
///
/// 是的话绝不能处置 `input`：删目录会把刚写好的密文一起删掉，原件和密文同时
/// 消失。两边都先规整成真实路径，`.`、软链接、大小写不同的写法都认得出来。
///
/// 任何一边规整失败时返回 `true`——拿不准就当成「在里面」，代价只是不删原件。
#[must_use]
pub fn output_inside_input(input: &Path, output: &Path) -> bool {
    let Ok(input) = input.canonicalize() else { return true };
    // 输出通常还不存在，往上找第一个存在的祖先
    let mut cur = Some(output);
    while let Some(p) = cur {
        // 相对路径 `out.omy` 的 parent 是空串，指当前目录
        let probe = if p.as_os_str().is_empty() { Path::new(".") } else { p };
        if let Ok(real) = probe.canonicalize() {
            return real.starts_with(&input);
        }
        cur = p.parent();
    }
    true
}

/// 核对单个密文文件（单文件或容器）与原件。返回空表示可以处置原件。
///
/// `orig` 是加密时**实际读取内容**的那个路径。
///
/// # Errors
///
/// 密文读不出、打不开、认证或内容哈希校验失败时返回。出错同样意味着不能动原件。
pub fn verify_file(enc: &Path, orig: &Path, keks: &[Kek]) -> Result<Vec<Problem>> {
    let head = crate::scan::read_header_area(enc)?;
    let opened = crate::file::open(&head, keks)?;
    let src = LocalFileSource::open(enc)?;

    if !opened.is_container() {
        let same = matches_disk(&src, &opened, orig)?;
        return Ok(if same { Vec::new() } else { vec![Problem::new(&[], ProblemKind::Differs)] });
    }

    // 先把整个载荷解一遍：索引里的逐文件哈希只说明「打包时读到的是什么」，
    // 载荷真的写对了要靠块认证与内容哈希
    decrypt_to_sink(&src, &opened, &mut |_| Ok(()), None)?;
    let idx = opened.folder_index()?;
    let entries: HashMap<&[String], &crate::container::ContainerEntry> =
        idx.entries.iter().map(|e| (e.path.as_slice(), e)).collect();

    let mut problems = Vec::new();
    walk_original(orig, &mut problems, &mut |item, problems| {
        let Some(e) = entries.get(item.comps.as_slice()) else {
            problems.push(Problem::new(&item.comps, ProblemKind::NotEncrypted));
            return Ok(());
        };
        let same = if let Some(target) = &item.link_target {
            e.kind == EntryKind::Symlink && e.target.as_ref() == Some(target)
        } else if item.is_dir {
            e.kind == EntryKind::Dir
        } else {
            // 没有哈希就无从确认，按不一致处理
            e.kind == EntryKind::File
                && e.hash.is_some()
                && std::fs::File::open(&item.path)
                    .and_then(crate::util::blake2b_256_reader)
                    .is_ok_and(|h| Some(h) == e.hash)
        };
        if !same {
            problems.push(Problem::new(&item.comps, ProblemKind::Differs));
        }
        Ok(())
    })?;
    Ok(problems)
}

/// 核对树形加密的产物与原目录。返回空表示可以处置原目录。
///
/// 与先解到临时目录再比对相比，这里边解边比、不落明文：密文常放在网盘同步
/// 目录或 U 盘上，明文哪怕只写出来几秒也会被同步走，中途断电还会留下来。
///
/// # Errors
///
/// 任一密文打不开或校验失败时返回。
pub fn verify_tree(
    enc_root: &Path,
    orig: &Path,
    keks: &[Kek],
    vault_salt: &[u8; 16],
    cipher: CipherId,
) -> Result<Vec<Problem>> {
    let dk = crate::tree::read_keys_sidecar(enc_root, keks, vault_salt, cipher)?;
    let children = |dir: &Path| -> Result<HashMap<String, PathBuf>> {
        let mut map = HashMap::new();
        for ent in std::fs::read_dir(dir)? {
            let ent = ent?;
            let disk = ent.file_name().to_string_lossy().into_owned();
            if disk == crate::dirname::DIRNAME_SIDECAR || disk == crate::dirsidecar::KEYS_SIDECAR {
                continue;
            }
            let path = ent.path();
            let plain = if path.is_dir() {
                crate::tree::decrypt_dir_name_at(&path, &disk, &dk, cipher)?
            } else {
                let head = crate::scan::read_header_area(&path)?;
                crate::file::open(&head, keks)?.filename()?
            };
            map.insert(plain, path);
        }
        Ok(map)
    };

    // 明文目录 → 它对应的密文目录里有哪些条目。walk_dir 保证父目录先被访问
    let mut dirs: HashMap<Vec<String>, HashMap<String, PathBuf>> = HashMap::new();
    dirs.insert(Vec::new(), children(enc_root)?);

    let mut problems = Vec::new();
    walk_original(orig, &mut problems, &mut |item, problems| {
        let Some((name, parent)) = item.comps.split_last() else { return Ok(()) };
        let enc = dirs.get(parent).and_then(|m| m.get(name)).cloned();
        // 树形存不下符号链接，加密时跳过了；它即使恰好与某个条目同名也不算在内
        let Some(enc) = enc.filter(|_| item.link_target.is_none()) else {
            problems.push(Problem::new(&item.comps, ProblemKind::NotEncrypted));
            return Ok(());
        };
        if item.is_dir != enc.is_dir() {
            problems.push(Problem::new(&item.comps, ProblemKind::Differs));
        } else if item.is_dir {
            dirs.insert(item.comps.clone(), children(&enc)?);
        } else {
            let head = crate::scan::read_header_area(&enc)?;
            let opened = crate::file::open(&head, keks)?;
            let src = LocalFileSource::open(&enc)?;
            if !matches_disk(&src, &opened, &item.path)? {
                problems.push(Problem::new(&item.comps, ProblemKind::Differs));
            }
        }
        Ok(())
    })?;
    Ok(problems)
}

/// 重新遍历原目录。遍历中跳过的条目一律记为「没加密进去」。
///
/// 必须**重新**遍历，不能拿加密时的那份清单来用：加密几十 GB 期间用户往目录里
/// 新存的文件不在那份清单里，而删目录会连它一起删掉。
fn walk_original(
    orig: &Path,
    problems: &mut Vec<Problem>,
    visit: &mut dyn FnMut(&crate::pack::WalkItem, &mut Vec<Problem>) -> Result<()>,
) -> Result<()> {
    let mut skipped = Vec::new();
    walk_dir(orig, &mut skipped, &mut |item| visit(item, problems))?;
    problems.extend(
        skipped
            .into_iter()
            .map(|s| Problem { path: s.path, kind: ProblemKind::NotEncrypted }),
    );
    Ok(())
}

/// 流式解密并与磁盘上的明文逐段比对。
fn matches_disk(
    src: &LocalFileSource,
    opened: &crate::file::OpenedFile,
    disk: &Path,
) -> Result<bool> {
    use std::io::Read as _;

    // 原件此刻打不开就当成不一致：结论同样是「别删」
    let Ok(file) = std::fs::File::open(disk) else { return Ok(false) };
    let mut disk = std::io::BufReader::new(file);
    let mut same = true;
    let mut buf = Vec::new();
    decrypt_to_sink(
        src,
        opened,
        &mut |plain| {
            buf.resize(plain.len(), 0);
            if same && (disk.read_exact(&mut buf).is_err() || buf != plain) {
                same = false;
            }
            Ok(())
        },
        None,
    )?;
    // 原件比解密结果长同样算不一致
    let mut extra = [0u8; 1];
    Ok(same && disk.read(&mut extra).is_ok_and(|n| n == 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Argon2Params;
    use crate::file::{EncryptOptions, RandomMaterial};

    const SALT: [u8; 16] = *b"original-tests!!";

    fn kek() -> Kek {
        Kek::from_password(b"pw", &SALT, Argon2Params::TEST_WEAK).unwrap()
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("omy-original-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src/子目录")).unwrap();
        std::fs::write(d.join("src/a.txt"), b"alpha").unwrap();
        std::fs::write(d.join("src/子目录/b.txt"), b"beta").unwrap();
        std::fs::write(d.join("src/empty"), b"").unwrap();
        d
    }

    fn opts() -> EncryptOptions {
        EncryptOptions { argon2: Argon2Params::TEST_WEAK, ..EncryptOptions::default() }
    }

    fn pack(dir: &Path) -> PathBuf {
        let p = crate::pack::pack_folder(&dir.join("src"), None).unwrap();
        let o = EncryptOptions { folder_index: Some(p.index.encode()), ..opts() };
        let enc =
            crate::file::encrypt(&p.payload, &[kek()], &SALT, &o, &RandomMaterial::generate())
                .unwrap();
        let out = dir.join("out.omy");
        std::fs::write(&out, &enc.bytes).unwrap();
        out
    }

    fn paths(v: &[Problem]) -> Vec<(&str, ProblemKind)> {
        v.iter().map(|p| (p.path.as_str(), p.kind)).collect()
    }

    /// 两种目录模式：完好时放行；之后新增、改动的文件都要被点名。
    ///
    /// 不这样会怎样：只查「包里有的对不对」时，新增的文件不会被发现，
    /// 删原目录时它跟着没了，哪里都没有副本。
    #[test]
    fn directory_problems_are_named_in_both_modes() {
        let d = scratch("dir");
        let orig = d.join("src");
        let container = pack(&d);
        let tree = crate::tree::encrypt_tree(&orig, &d, &[kek()], &SALT, &opts(), None).unwrap();
        let both = || {
            [
                verify_file(&container, &orig, &[kek()]).unwrap(),
                verify_tree(&tree.root, &orig, &[kek()], &SALT, opts().cipher).unwrap(),
            ]
        };

        for v in both() {
            assert_eq!(paths(&v), [], "完好的产物必须放行，否则删原件这个功能就废了");
        }

        std::fs::write(orig.join("子目录/new.txt"), b"saved during packing").unwrap();
        std::fs::write(orig.join("a.txt"), b"alphA").unwrap();
        for v in both() {
            assert_eq!(
                paths(&v),
                [("a.txt", ProblemKind::Differs), ("子目录/new.txt", ProblemKind::NotEncrypted)]
            );
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// 树形模式存不下的符号链接必须拦住处置；容器模式存得下，应当放行。
    ///
    /// 不这样会怎样：链接在加密时被跳过，原目录照删，用户丢的是链接本身。
    #[cfg(unix)]
    #[test]
    fn symlinks_block_only_the_mode_that_drops_them() {
        let d = scratch("link");
        let orig = d.join("src");
        std::os::unix::fs::symlink("nowhere", orig.join("dangling")).unwrap();
        let container = pack(&d);
        let tree = crate::tree::encrypt_tree(&orig, &d, &[kek()], &SALT, &opts(), None).unwrap();

        assert_eq!(paths(&verify_file(&container, &orig, &[kek()]).unwrap()), []);
        assert_eq!(
            paths(&verify_tree(&tree.root, &orig, &[kek()], &SALT, opts().cipher).unwrap()),
            [("dangling", ProblemKind::NotEncrypted)]
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// 单文件：内容变了、变长了都不能放行；载荷损坏要报错。
    ///
    /// 不这样会怎样：GUI 以前只验头部。磁盘写坏了载荷时头部照样打得开，原件
    /// 一删，剩下的是一份永远解不出来的密文。
    #[test]
    fn single_file_is_compared_byte_for_byte() {
        let d = scratch("file");
        let orig = d.join("src/a.txt");
        let enc = crate::file::encrypt(
            b"alpha",
            &[kek()],
            &SALT,
            &opts(),
            &RandomMaterial::generate(),
        )
        .unwrap();
        let out = d.join("a.omy");
        std::fs::write(&out, &enc.bytes).unwrap();
        assert_eq!(paths(&verify_file(&out, &orig, &[kek()]).unwrap()), []);

        std::fs::write(&orig, b"alpha and more").unwrap();
        assert_eq!(verify_file(&out, &orig, &[kek()]).unwrap().len(), 1, "变长了也算不一致");

        std::fs::write(&orig, b"alpha").unwrap();
        let mut broken = enc.bytes.clone();
        *broken.last_mut().unwrap() ^= 1;
        std::fs::write(&out, &broken).unwrap();
        assert!(verify_file(&out, &orig, &[kek()]).is_err(), "载荷损坏必须报错");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// 输出在输入目录里面要认得出来，各种写法都要。
    ///
    /// 不这样会怎样：`omy encrypt . --original delete` 会先写出密文，再把当前
    /// 目录连同密文一起清空，两份都没了。
    #[test]
    fn output_inside_input_is_detected() {
        let d = scratch("inside");
        let src = d.join("src");
        assert!(output_inside_input(&src, &src.join("x.omy")));
        assert!(output_inside_input(&src, &src.join("子目录/../x.omy")));
        assert!(output_inside_input(&src, &src.join("还没建/x.omy")));
        assert!(!output_inside_input(&src, &d.join("src.omy")), "名字前缀相同不算在里面");
        assert!(!output_inside_input(&src, &d.join("out/x.omy")));
        std::fs::remove_dir_all(&d).unwrap();
    }
}

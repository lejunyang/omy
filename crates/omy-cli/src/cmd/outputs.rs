//! 写出文件前的把关：不静默盖掉已有的东西，加密与解密共用。

use anyhow::{Result, bail};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// 输出已经在那里、又没加 `--force`。
pub(crate) fn output_exists(p: &Path) -> anyhow::Error {
    anyhow::anyhow!("{} 已存在；确认要覆盖请加 --force", p.display())
}

/// 一次命令里写过哪些输出。
#[derive(Debug, Default)]
pub(crate) struct Outputs {
    force: bool,
    /// 存真实路径：大小写不敏感的文件系统上 `A.jpg` 与 `a.jpg` 是同一个输出，
    /// 光比字面路径查不出来。
    written: HashSet<PathBuf>,
    swept: HashSet<PathBuf>,
}

impl Outputs {
    pub(crate) fn new(force: bool) -> Self {
        Self { force, ..Self::default() }
    }

    /// 临写之前调用：`path` 能不能写。
    ///
    /// # Errors
    ///
    /// - 已经存在，且没加 `--force`
    /// - 是本次命令刚写出的：`--force` 只表示愿意覆盖原来就有的，不表示愿意
    ///   让这一批里的后一个盖掉前一个
    /// - 就是输入文件自己：解开后的名字与密文相同时，覆盖等于毁掉密文
    pub(crate) fn claim(&mut self, input: &Path, path: &Path) -> Result<()> {
        if let Ok(real) = path.canonicalize() {
            if self.written.contains(&real) {
                bail!(
                    "{} 刚由本次命令写出，再写会覆盖前一个输入的结果；请分开输出到不同目录",
                    path.display()
                );
            }
            if input.canonicalize().is_ok_and(|i| i == real) {
                bail!("{} 就是输入文件本身，请用 -o 或 --output-dir 指定别的位置", path.display());
            }
        }
        // 不用 exists()：指向不存在位置的符号链接也算「那里有东西」
        if !self.force && path.symlink_metadata().is_ok() {
            return Err(output_exists(path));
        }
        // 上次写到一半被强行结束留下的临时文件，趁这时清掉；每个目录扫一次就够
        if let Some(dir) = path.parent() {
            let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
            if self.swept.insert(dir.to_path_buf()) {
                omy_core::fsatomic::cleanup_stale(dir);
            }
        }
        Ok(())
    }

    /// 写完之后登记。
    pub(crate) fn done(&mut self, path: &Path) {
        if let Ok(real) = path.canonicalize() {
            self.written.insert(real);
        }
    }
}

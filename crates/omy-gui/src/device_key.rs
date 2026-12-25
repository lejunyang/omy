//! 设备密钥：用系统生物识别免密解锁。
//!
//! # 它在这一层要做三件事
//!
//! 1. 告诉界面「这个库能不能用、挂没挂」——决定要不要显示那个按钮
//! 2. 挂载（需要先验一次密码）
//! 3. 免密解锁：从 OS 密钥库取出密钥，装进会话
//!
//! # 为什么挂载要先验密码
//!
//! 不验的话，任何能碰到这台机器的人都可以给别人的文件挂一把自己的设备
//! 密钥，此后凭指纹就能打开——那等于「物理接触 = 访问权」。
//!
//! # 装入会话用累加语义
//!
//! 走 `add_kek` 而不是 `insert_kek`：用户按了指纹之后，之前手动输入的
//! 密码不该消失。后者只要 label 撞上就会静默挤掉一条，而那条可能正是
//! 他刚输的另一个库的密码。

use crate::commands::{CmdError, CmdResult, Shared};
use omy_core::crypto::Kek;
use omy_secret::Protector as _;
use tauri::State;

/// 服务名，与 CLI 保持一致——否则 CLI 挂的设备密钥 GUI 找不到。
const DEVICE_SERVICE: &str = "omy";

/// 一个目录里所有库的 vault_salt。
///
/// 前端给的是目录而不是盐，与解锁路径保持一致：让前端自己去拼盐会多一层
/// 没人验证的转换，而且它得先知道「同一个目录里可能有多个库」这件事。
///
/// 返回**全部**而不是第一个。实测踩过：用户的「文档」里有两个不同盐的库，
/// 只看第一个的话，设备密钥挂在第二个库上时界面查到「未启用」，Hello 按钮
/// 直接不出现——而用户明明挂过，只能以为功能坏了。随手加密几个文件就会
/// 形成这种目录，它一点都不罕见。
fn salts_of_dir(dir: &str) -> CmdResult<Vec<[u8; 16]>> {
    let vaults = crate::commands::vault_params_of(dir.to_owned())?;
    let salts: Vec<[u8; 16]> = vaults
        .iter()
        .filter_map(|v| crate::commands::parse_salt(&v.salt))
        .collect();
    if salts.is_empty() {
        return Err(CmdError::code("no_vault_found"));
    }
    Ok(salts)
}

/// 设备密钥在这台机器上的状态。
#[derive(Debug, serde::Serialize)]
pub struct DeviceKeyStatus {
    /// 这台机器支不支持（系统生物识别可用）。
    ///
    /// false 时界面不该显示任何设备密钥入口——摆一个点了就报错的按钮
    /// 比没有更糟。
    pub available: bool,
    /// 不支持的原因，给界面显示。available 为 true 时为空串。
    pub reason: String,
    /// 这个库有没有挂过设备密钥。
    pub enrolled: bool,
}

/// 查询设备密钥状态。
///
/// **不会弹 Hello**：用户只是想看看状态，为此弹窗很突兀。代价是
/// `enrolled` 的判断只看「有没有那份密文」，不验证它还能不能解开——
/// 清除生物识别之后这里仍会报 true，直到真去解锁才失败。
///
/// 这个取舍是有意的：让状态查询免打扰，比让它绝对准确更要紧。真正的
/// 失败路径（解锁时）已经有明确的错误提示。
///
/// # Errors
///
/// 盐格式不对时返回 `bad_salt`。
#[tauri::command]
pub async fn device_key_status(dir: String) -> CmdResult<DeviceKeyStatus> {
    let salts = salts_of_dir(&dir)?;
    let p = match omy_secret::device_protector(DEVICE_SERVICE) {
        Ok(p) => p,
        Err(e) => {
            return Ok(DeviceKeyStatus {
                available: false,
                reason: e.to_string(),
                enrolled: false,
            });
        }
    };
    // 任一库挂了就算这个位置启用了。只看第一个的话，挂在第二个库上的
    // 设备密钥会被当成没挂，免密按钮直接不出现——而用户明明挂过
    let enrolled = salts
        .iter()
        .any(|s| p.has(&omy_core::devicekey::slot_id(s)));
    Ok(DeviceKeyStatus { available: true, reason: String::new(), enrolled })
}

/// 用设备密钥解锁，把 KEK 装进会话。
///
/// 会弹系统生物识别确认。
///
/// # Errors
///
/// - `device_key_unavailable`：这台机器不支持生物识别
/// - `device_key_not_enrolled`：这个库没挂过
/// - `user_cancelled`：用户在生物识别弹窗上取消了
#[tauri::command]
pub async fn device_key_unlock(
    state: State<'_, Shared>,
    dir: String,
) -> CmdResult<crate::commands::UnlockResult> {
    let salts = salts_of_dir(&dir)?;

    let ticket = state.ticket();
    // 生物识别确认会阻塞等用户，绝不能占着异步执行器——那会让整个界面僵住
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        let p = omy_secret::device_protector(DEVICE_SERVICE)
            .map_err(|e| CmdError::with(
                "device_key_unavailable",
                serde_json::json!({ "detail": e.to_string() }),
            ))?;
        // 先挑出真正挂过的那些库，再去解封。
        //
        // 顺序很重要：先 has() 后 retrieve()，因为 retrieve 会弹生物识别确认。
        // 反过来的话，一个混着三个库的目录会连弹三次，其中两次注定失败
        let mounted: Vec<[u8; 16]> = salts
            .iter()
            .copied()
            .filter(|s| p.has(&omy_core::devicekey::slot_id(s)))
            .collect();
        if mounted.is_empty() {
            return Err(CmdError::code("device_key_not_enrolled"));
        }

        // 一次生物识别确认解封所有挂过的库。
        //
        // 保管后端那边每个库各有一把密钥，但门禁是按进程的会话给的，所以
        // 用户只需确认一次
        let mut keks: Vec<([u8; 16], Kek)> = Vec::new();
        for salt in &mounted {
            let id = omy_core::devicekey::slot_id(salt);
            let secret = p.retrieve(&id).map_err(|e| match e {
                omy_secret::Error::NotFound => CmdError::code("device_key_not_enrolled"),
                omy_secret::Error::UserCancelled => CmdError::code("user_cancelled"),
                other => CmdError::with(
                    "device_key_failed",
                    serde_json::json!({ "detail": other.to_string() }),
                ),
            })?;
            keks.push((*salt, omy_core::devicekey::kek_from_secret(&secret, salt)));
        }

        // 返回 None 说明等用户确认期间应用锁定过（或锁中毒）。
        // 那时如实报没有解锁，不能假装装入成功——界面会显示已解锁
        // 而实际会话是空的
        ticket
            .with_session(|s| {
                // 累加而非替换：手动输入的密码不该因为按了指纹而消失
                let mut added = 0usize;
                for (salt, kek) in keks {
                    if s.add_kek(
                        "这台设备",
                        omy_core::session::CredentialKind::Device,
                        &salt,
                        kek,
                    ) {
                        added += 1;
                    }
                }
                (s.len(), added > 0)
            })
            .ok_or_else(|| CmdError::code("locked_meanwhile"))
    })
    .await
    .map_err(|_| CmdError::code("internal"))??;

    let (total, added) = outcome;
    Ok(crate::commands::UnlockResult { credentials: total, vaults_unlocked: 1, added })
}

/// 给一个库挂上设备密钥。
///
/// 需要先验一次密码。之后每次解锁只要生物识别确认。
///
/// # Errors
///
/// - `device_key_unavailable`：这台机器不支持
/// - `wrong_password`：密码打不开那个样本文件
#[tauri::command]
pub async fn device_key_enroll(path: String, password: String) -> CmdResult<DeviceKeyEnrollResult> {
    if password.is_empty() {
        return Err(CmdError::code("empty_password"));
    }
    tauri::async_runtime::spawn_blocking(move || {
        let p = omy_secret::device_protector(DEVICE_SERVICE).map_err(|e| {
            CmdError::with("device_key_unavailable", serde_json::json!({ "detail": e.to_string() }))
        })?;
        enroll(p.as_ref(), std::path::Path::new(&path), password.as_bytes())
    })
    .await
    .map_err(|_| CmdError::code("internal"))?
}

/// 挂载结果。
#[derive(Debug, serde::Serialize)]
pub struct DeviceKeyEnrollResult {
    /// 改写了几个文件。
    pub files_changed: usize,
    /// 没改成的文件，仍然要用密码打开。
    pub failed: Vec<String>,
    /// 用着别的密码、这次没有处理的文件数。
    pub skipped: usize,
    /// 可能顶掉了某个文件上的恢复码。
    pub recovery_at_risk: bool,
}

fn enroll(
    p: &dyn omy_secret::Protector,
    target: &std::path::Path,
    password: &[u8],
) -> CmdResult<DeviceKeyEnrollResult> {
    // 先验密码再碰保管后端：反过来会白弹一次生物识别确认，还留下一把用不到的密钥
    let plan = omy_core::devicekey::plan_enroll(target, password).map_err(|e| match e {
        omy_core::Error::Io(_) => CmdError::code("io_error"),
        _ => CmdError::code("not_omy_file"),
    })?;
    if plan.vaults.is_empty() {
        return Err(if plan.skipped.is_empty() {
            CmdError::with(
                "no_omy_file_found",
                serde_json::json!({ "dir": target.display().to_string() }),
            )
        } else {
            CmdError::code("wrong_password")
        });
    }
    let mut out = DeviceKeyEnrollResult {
        files_changed: 0,
        failed: Vec::new(),
        skipped: plan.skipped.len(),
        recovery_at_risk: false,
    };
    for vault in &plan.vaults {
        let id = omy_core::devicekey::slot_id(&vault.vault_salt);
        let (secret, created) = secret_for(p, &id)?;
        let rep = vault.enroll(&omy_core::devicekey::kek_from_secret(&secret, &vault.vault_salt));
        // 一个文件都没改成就把刚存的密钥撤掉。留着的话界面会显示「已启用」，
        // 而按了指纹什么也打不开
        if rep.changed == 0 && created {
            let _ = p.delete(&id);
        }
        out.files_changed = out.files_changed.saturating_add(rep.changed);
        out.failed.extend(crate::keymgmt::failed_names(&rep));
        out.recovery_at_risk |= rep.may_have_evicted;
    }
    if out.files_changed == 0 {
        return Err(CmdError::with("rewrite_failed", serde_json::json!({ "files": out.failed })));
    }
    Ok(out)
}

/// 取这个库的设备密钥，没有就生成一把。第二个值表示是不是刚生成的。
fn secret_for(
    p: &dyn omy_secret::Protector,
    id: &str,
) -> CmdResult<(omy_secret::ProtectKey, bool)> {
    let failed = |code: &str, e: omy_secret::Error| {
        CmdError::with(code, serde_json::json!({ "detail": e.to_string() }))
    };
    match p.retrieve(id) {
        Ok(k) => Ok((k, false)),
        Err(omy_secret::Error::NotFound) => {
            let k = omy_secret::random_key();
            p.store(id, &k).map_err(|e| failed("device_key_store_failed", e))?;
            Ok((k, true))
        }
        Err(omy_secret::Error::UserCancelled) => Err(CmdError::code("user_cancelled")),
        Err(e) => Err(failed("device_key_failed", e)),
    }
}

/// 移除这个库的设备密钥。
///
/// 只清 OS 密钥库里那把密钥，不动文件：没了钥匙那个槽位就是一段随机字节，
/// 与空槽不可区分，留着不影响任何事。要精确清掉它得先解开文件，
/// 反而多一次生物识别确认。
///
/// # Errors
///
/// 这台机器不支持时返回 `device_key_unavailable`。
#[tauri::command]
pub async fn device_key_forget(dir: String) -> CmdResult<()> {
    let salts = salts_of_dir(&dir)?;
    tauri::async_runtime::spawn_blocking(move || {
        let p = omy_secret::device_protector(DEVICE_SERVICE).map_err(|e| {
            CmdError::with(
                "device_key_unavailable",
                serde_json::json!({ "detail": e.to_string() }),
            )
        })?;
        // 清掉这个目录里所有库的设备密钥。
        //
        // 「关闭免密解锁」在用户看来是对这个位置说的，只清第一个库会
        // 留下一个他以为已经关掉、实际还在的密钥
        for salt in &salts {
            let id = omy_core::devicekey::slot_id(salt);
            p.delete(&id).map_err(|e| {
                CmdError::with(
                    "device_key_failed",
                    serde_json::json!({ "detail": e.to_string() }),
                )
            })?;
        }
        Ok(())
    })
    .await
    .map_err(|_| CmdError::code("internal"))?
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use omy_core::crypto::Argon2Params;
    use omy_core::file::{EncryptOptions, RandomMaterial, encrypt};
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// 不弹系统确认框的保管后端。
    #[derive(Default)]
    struct FakeStore(Mutex<HashMap<String, [u8; 32]>>);

    impl omy_secret::Protector for FakeStore {
        fn name(&self) -> &'static str {
            "fake"
        }
        fn retrieve(&self, id: &str) -> omy_secret::Result<omy_secret::ProtectKey> {
            let map = self.0.lock().unwrap();
            map.get(id).map(|k| omy_secret::ProtectKey::new(*k)).ok_or(omy_secret::Error::NotFound)
        }
        fn store(&self, id: &str, key: &omy_secret::ProtectKey) -> omy_secret::Result<()> {
            self.0.lock().unwrap().insert(id.to_owned(), **key);
            Ok(())
        }
        fn delete(&self, id: &str) -> omy_secret::Result<()> {
            self.0.lock().unwrap().remove(id);
            Ok(())
        }
    }

    fn put(path: &std::path::Path, pw: &str, salt: &[u8; 16]) {
        let kek = Kek::from_password(pw.as_bytes(), salt, Argon2Params::TEST_WEAK).unwrap();
        let opts = EncryptOptions { argon2: Argon2Params::TEST_WEAK, ..EncryptOptions::default() };
        let enc = encrypt(b"hello", &[kek], salt, &opts, &RandomMaterial::generate()).unwrap();
        std::fs::write(path, enc.bytes).unwrap();
    }

    #[test]
    fn a_key_is_only_kept_when_some_file_accepted_it() {
        let dir = std::env::temp_dir().join(format!("omy-dk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = FakeStore::default();

        // 不这样会怎样：空文件夹、密码输错都会先存下密钥，设置页显示「已启用」
        assert_eq!(enroll(&store, &dir, b"pw").unwrap_err().code, "no_omy_file_found");
        let file = dir.join("a.omy");
        put(&file, "pw", b"0123456789abcdef");
        assert_eq!(enroll(&store, &dir, b"typo").unwrap_err().code, "wrong_password");
        assert!(store.0.lock().unwrap().is_empty());

        // 文件改不了（只读）时也一样：撤掉刚存的密钥
        #[cfg(windows)]
        {
            let hold = std::fs::OpenOptions::new().read(true).open(&file).unwrap();
            let mut perm = hold.metadata().unwrap().permissions();
            perm.set_readonly(true);
            std::fs::set_permissions(&file, perm.clone()).unwrap();
            let failed = enroll(&store, &dir, b"pw");
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            std::fs::set_permissions(&file, perm).unwrap();
            assert_eq!(failed.unwrap_err().code, "rewrite_failed");
            assert!(store.0.lock().unwrap().is_empty());
        }

        let out = enroll(&store, &dir, b"pw").unwrap();
        assert_eq!((out.files_changed, out.failed.len(), out.skipped), (1, 0, 0));
        assert_eq!(store.0.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

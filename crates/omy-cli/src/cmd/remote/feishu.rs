//! 飞书登录的终端外壳；协议、加密存档和位置注册全部复用 omy-remote。
use std::path::PathBuf;
use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;
use super::Ctx;
use omy_remote::feishu::{auth::{AppCredentials, OAuthClient}, register};

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// 用自己的 App ID／App Secret 设备授权；只输出官方链接，不开回调端口
    Login(LoginArgs),
}
#[derive(Debug, Args)]
pub struct LoginArgs {
    /// 飞书自建应用的公开 App ID
    #[arg(long)]
    pub app_id: String,
    /// 位置显示名，留空取账号名
    #[arg(long, default_value="")]
    pub name: String,
    /// 普通文件夹 token 或飞书 /drive/folder/ 链接，留空为我的云盘
    #[arg(long, default_value="")]
    pub root_folder: String,
    /// 请求写入权限，未指定时只读
    #[arg(long)]
    pub writable: bool,
    /// App Secret 从环境变量读取，传变量名而非秘密值
    #[arg(long, conflicts_with_all=["app_secret_file","app_secret_stdin"])]
    pub app_secret_env: Option<String>,
    /// App Secret 从文件首行读取
    #[arg(long, conflicts_with_all=["app_secret_env","app_secret_stdin"])]
    pub app_secret_file: Option<PathBuf>,
    /// App Secret 从标准输入首行读取
    #[arg(long, conflicts_with_all=["app_secret_env","app_secret_file"])]
    pub app_secret_stdin: bool,
}
pub fn run(ctx: &Ctx, cmd: &Cmd) -> Result<()> {
    match cmd { Cmd::Login(args) => login(ctx,args) }
}
fn login(ctx: &Ctx, args: &LoginArgs) -> Result<()> {
    let config = register::config_path(ctx.config_path)?;
    let root = register::root_folder(&args.root_folder)?;
    let source=crate::password::PasswordSource { env:args.app_secret_env.clone(),file:args.app_secret_file.clone(),stdin:args.app_secret_stdin };
    let secret=Zeroizing::new(crate::password::read_password(&source,"飞书应用 App Secret",false)?);
    let text=std::str::from_utf8(&secret)?;
    let app=AppCredentials::new(args.app_id.clone(),text.to_owned())?;
    let rt=super::rt()?;
    rt.block_on(async {
        let oauth=OAuthClient::new()?;
        let device=oauth.begin(&app,args.writable).await?;
        eprintln!("请在浏览器完成飞书授权（{}秒有效）\n{}\n验证码 {}\n正在等待授权，Ctrl+C 可取消。",device.prompt.expires_in,device.prompt.verification_uri,device.prompt.user_code);
        let cancel=CancellationToken::new();
        let signal=cancel.clone();
        let job=tokio::spawn(async move { if tokio::signal::ctrl_c().await.is_ok() { signal.cancel(); } });
        let result=oauth.poll(&app,&device,&cancel).await;
        job.abort();
        let tokens=result?;
        if args.writable && !tokens.has_scope("drive:drive") { bail!("飞书未授予请求的云盘写权限，请在自建应用开通 drive:drive 后重新授权"); }
        let account=oauth.account(&tokens).await?;
        let saved=register::save(&config,app,account,tokens,&args.name,&root,args.writable).await?;
        ctx.out.result(&format!("已授权飞书位置 {}（{}）",saved.name,if args.writable {"可写，文件夹权限由服务端检查"}else{"只读"}),
            &serde_json::json!({"id":saved.id,"name":saved.name,"kind":saved.kind,"writable":saved.writable,"session_saved":true}));
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use crate::Cli;
    /// 不这样会怎样：新命令不可达或允许 App Secret 明文参数进入进程列表。
    #[test]
    fn login_is_reachable_and_secret_channels_are_exclusive() {
        assert!(Cli::try_parse_from(["omy","remote","feishu","login","--app-id","cli_test","--app-secret-env","SECRET","--writable"]).is_ok(),"CLI 必须可达");
        assert!(Cli::try_parse_from(["omy","remote","feishu","login","--app-id","cli_test","--app-secret","secret"]).is_err(),"秘密不能放参数");
        assert!(Cli::try_parse_from(["omy","remote","feishu","login","--app-id","cli_test","--app-secret-env","SECRET","--app-secret-stdin"]).is_err(),"通道互斥不能静默择一");
    }
}

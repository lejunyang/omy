//! 飞书普通云盘文件：设备授权与凭据保管独立于文件解密。
//! 只接用户自己的应用，不借用宿主工具的登录态或私有协议。

pub mod auth;
pub mod session;

#[cfg(test)]
mod tests;

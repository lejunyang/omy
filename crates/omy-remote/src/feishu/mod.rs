//! 飞书普通云盘文件：设备授权与凭据保管独立于文件解密。
//! 只接用户自己的应用，不借用宿主工具的登录态或私有协议。

pub mod auth;
pub mod permissions;
pub mod preflight;
pub mod session;
pub mod store;
pub mod register;
pub use store::{FeishuConfig, FeishuStore};

#[cfg(test)]
mod store_tests;

#[cfg(test)]
mod tests;

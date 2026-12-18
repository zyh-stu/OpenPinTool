//! 首选项的纯模型层。
//!
//! 分两层：本模块下的 [`draft`] 只做「配置 ↔ 表单草稿」的映射、校验与恢复默认，
//! 不依赖 egui、不读写文件、不注册热键；窗口层（后续票）只调用这里，
//! 因此字段校验、热键规范化、自启状态优先这些规则都能脱离界面测试。
//! 目录展开与 autostart 条目状态由调用方注入，测试不碰真实用户目录。

pub mod actions;
pub mod draft;
pub mod window;

pub use window::run;

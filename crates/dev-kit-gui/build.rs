//! 构建脚本：把 Slint 界面编译为 Rust 代码。
//!
//! 所属层：GUI 构建期脚本（非运行时模块）。
//! 关键约束：界面定义唯一来源是 ui/main.slint，本脚本只调用编译，不含业务逻辑。

fn main() {
    // 编译 Slint 界面；失败时终止构建并给出原因。
    slint_build::compile("ui/main.slint").expect("编译 Slint 界面失败");
}

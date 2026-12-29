# rcc

实验性的 C 编译器。目前的首个目标是 **Windows x86-64 的 MSVC ABI**。
前端由 `cpp_toolchain` 和 `cpp_parser` 提供，翻译单元由同项目的
`cpp_code_analysis` 编排；Cranelift 生成 COFF 目标文件，再通过 Clang 驱动调用
MSVC 的 `link.exe`。Clang 不负责编译用户的 C 源码。

## 环境和运行

需要 Rust、目标为 `x86_64-pc-windows-msvc` 的 Clang、MSVC 构建工具及
Windows SDK（包含 UCRT）。可以用 `RCC_CLANG` 指定 `clang.exe` 的路径。

```powershell
cargo run -- examples\hello.c -o hello.exe
.\hello.exe

# 只生成目标文件
cargo run -- examples\hello.c -c -o hello.obj
```

目前使用已安装的 Clang 资源头文件和 Windows SDK 的系统头文件，不随项目分发头文件。
Clang 头文件采用 Apache-2.0 WITH LLVM-exception，而不是 MIT 协议。UCRT 的
`stdio.h` 使用 `_NO_CRT_STDIO_INLINE` 声明模式，并链接
`legacy_stdio_definitions.lib`。

## 当前范围

这是验证代码生成的最小实现，并不是完整的 C 编译器：支持简单函数声明与定义、
`int` 局部变量、整数字面量与算术、窄字符串、直接调用及 `return`；变参调用目前仅
支持整数和指针。尚不支持控制流、全局变量、聚合类型、浮点数或变参函数定义。
程序入口目前只支持 `int main(void)` 或 `int main()`。
已识别但尚未实现的用户语法会报错，不会交给 Clang 代编译；当前不保证完整的语义检查。

头文件处理仍继承 `cpp_toolchain` 的实验性限制；无法解析的头文件、递归或重复的
无保护头文件会报错。当前不支持用户自定义 pragma（`#pragma once` 除外）。
预定义宏取自本机 Clang，但这不代表 rcc 已实现 Clang 的所有内建功能或扩展。

```powershell
cargo test
```

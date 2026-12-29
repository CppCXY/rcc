# rcc

用 Rust 实现的实验性 C 编译器，目标为 **Windows x86-64 / MSVC ABI**。
C 源码由 `rcc` 自己完成预处理、解析、类型检查、IR 降低和代码生成；Clang 只用于
查询系统头文件/预定义宏，以及作为 MSVC 链接器的驱动。`cpp_code_analysis`
（语言服务器的分析/索引层）已经移除，不再作为依赖。

## 架构

```
src/
  frontend/      预处理与解析
  lower/         语义检查、CST 直接降低并写入 arena HIR
  ir/            持久 HIR 与类型 arena
  backend/       Backend trait 与 Cranelift 实现
  driver/        GCC/Clang 风格命令行、编译编排、链接
```

- **frontend**：直接调用 `cpp_toolchain` 的底层预处理接口（宏、条件编译、`cook`），
  自行递归展开 `#include`、维护包含栈和 `#pragma once`，并生成“预处理文本偏移 ->
  源文件与源码位置”的映射。系统头文件路径和预定义宏来自一次
  `clang -dM -E -v -x c ...` 探测；解析器是 `cpp_parser`。
- **ir**：最终 HIR 全部使用 arena（连续 `Vec` + 索引 ID）：
  - 类型按结构哈希驻留到 `TypeTable`，表达式/语句/局部/全局通过 `TypeId` 引用；
  - 表达式在 `Program::exprs` 中，通过 `ExprId` 引用子表达式；
  - 语句在 `Program::stmts` 中，通过 `StmtId` 引用子语句与函数体。
  递归边不再使用 `Box` 指针，克隆、释放和遍历都是浅层的。
- **lower**：lowering 直接把类型驻留为 `TypeId`、把表达式和语句追加到
  `Program::exprs`/`Program::stmts`，子节点立即用 `ExprId`/`StmtId` 连接；不存在
  内部递归构造树，也没有后续展平步骤。CST 的提升过程仍是递归遍历，因此编译工作
  在预留 128 MiB 栈空间的 worker 线程中执行，以防极深源码耗尽默认线程栈。
- **backend**：`backend::Backend` trait 只依赖 arena HIR 与源位置映射，返回目标文件
  字节。当前实现 `CraneliftBackend`（COFF、`.pdata`/`.xdata` unwind 信息）；
  驱动层不依赖 Cranelift 的具体 API，后续可以替换或增加 LLVM、自研机器码等后端。
- **driver**：解析 GCC/Clang 风格选项，支持多源文件、编译/预处理/仅语法检查、
  目标文件与已有 `.obj`/`.lib` 混合链接。

## 环境和构建

需要 Rust、目标为 `x86_64-pc-windows-msvc` 的 Clang、MSVC 构建工具和 Windows SDK
（含 UCRT）。可以用 `RCC_CLANG` 指定 `clang.exe` 的路径。

```powershell
cargo build --release
cargo test
```

系统头文件使用本机 Clang 资源目录和 Windows SDK，不随项目分发。Clang 头文件采用
Apache-2.0 WITH LLVM-exception；UCRT 的 `stdio.h` 以 `_NO_CRT_STDIO_INLINE` 模式
展开，链接时附加 `legacy_stdio_definitions.lib`。

## 命令行

对外接口按 GCC/Clang 的常用拼写设计：

```powershell
rcc examples\hello.c -o hello.exe
rcc examples\hello.c -c -o hello.obj
rcc hello.obj -o hello.exe
rcc -E -I include -DFEATURE=1 -std=c17 source.c -o source.i
rcc -S source.c -o source.s
rcc -fsyntax-only source.c
```

已支持的主要选项：

- 模式：`-c`、`-E`、`-S`（当前输出 rcc 目标文件的 LLVM objdump 反汇编清单）、
  `-fsyntax-only`、`-o`
- 预处理：`-I`、`-isystem`、`-D`、`-U`、`-include`、`-std=c89/c99/c11/c17/c23`
- 目标/优化：`-m64`、`-O0/-O1/-O2/-O3/-Os/-Oz/-Og`（映射到 Cranelift 优化等级）
- 诊断：`-Wall`、`-Wextra`、`-Werror`、`-w` 及一般 `-W*`（目前只有 `#warning`
  会实际产生警告）
- 链接：`-l`、`-L`、`-Wl,`、`-Xlinker`、`-shared`、`-static`
- 兼容性透传：`-g*`、`-f*`、`-pthread`、`-x c`
- 信息：`-h`、`--help`、`--version`

`-Wl,` 后的参数会原样交给链接驱动；例如 `-Wl,/SUBSYSTEM:CONSOLE`。未知选项会明确
报错而不是静默忽略。多个源文件可以用 `-c` 一次编译（每个源文件生成一个 `.obj`），
也可以与已有的 `.obj` 一起交给链接模式。

## 当前 C 支持范围

已经覆盖 cJSON 这类真实 C 程序所需的核心子集：

- 类型：`void`、`_Bool`、`char`/`signed char`/`unsigned char`、`short`、`int`、
  `long`（Windows 下 32 位）、`long long`、`float`、`double`、指针、数组、
  结构体、联合、枚举、typedef、函数指针
- 声明：全局变量（含函数指针/字符串/聚合初始化与重定位）、`extern`/`static`、
  块内 `static`/`extern`、局部变量、聚合/数组初始化（含字符串和常见指定初始化器）
- 表达式：整数/浮点/字符/字符串字面量、全部常见算术/位运算/比较/逻辑运算、
  短路的 `&&`/`||`、条件运算符、逗号、赋值与复合赋值、前后缀 `++`/`--`、
  `sizeof`/`_Alignof`、显式/隐式数值转换、指针算术与下标、`->`/`.`
- 语句：块、`if/else`、`while`、`do/while`、`for`、`switch/case/default`（含贯穿）、
  `break`、`continue`、`goto`/标签、声明与返回
- 函数与 ABI：普通/递归函数、间接调用、Windows x64 变参调用（包括 `printf`/
  `sprintf` 的浮点参数通用寄存器槽位）、结构体按引用传递与按字段访问
- 少量编译器内建：`__builtin_nanf`/`__builtin_inf*`/`__builtin_huge_val*`、
  `__builtin_fpclassify`、`__builtin_expect`
- 常见 Windows/MSVC 声明装饰：`__declspec(dllimport/dllexport/deprecated)`、
  `__cdecl`/`__stdcall` 等（x64 下调用约定等价）

明确的限制（会在编译期报错，而不是交给 Clang 代编）：

- 尚不支持按值传递/返回结构体或联合、位域、变长数组、可变参数函数定义
  （`int f(int n, ...) { ... }`）、`_Complex`、宽字符串、C11 `_Generic`、
  `thread_local`
- 系统头文件中的 `inline`/`__inline` 函数定义会被跳过，调用它们会报未声明或链接失败
- 不实现完整 C 语义诊断（如所有未定义行为、完整原型兼容性检查）；解析/类型错误
  会报告首个错误及源文件行列
- `#pragma pack` 等打包布局不生效（按自然对齐布局）；`#line` 不影响诊断位置；
  预处理对 `#include MACRO` 只支持简单对象宏展开
- `-g` 只接受不生成 DWARF/CodeView 调试信息；`-S` 输出是目标文件的反汇编清单，
  不是可重新汇编的 GCC 汇编文本

## 验收：真实 cJSON 1.7.18

cJSON 1.7.18 只作为本地验收语料，**不进入仓库**。需要复现时，把上游
`cJSON.c`、`cJSON.h` 放到被 `.gitignore` 忽略的 `corpus/` 目录；集成测试会自动用
内嵌的冒烟程序编译完整 cJSON（约 2,700 行），验证对象/数组/数字/布尔/空值解析、
`cJSON_PrintUnformatted` 往返、`cJSON_CreateObject`/`cJSON_Add*`/`cJSON_Duplicate`
以及构造结果的严格字符串比较。缺少本地语料时该测试会明确跳过，其余集成测试照常运行。
本地把 `corpus/cJSON.c` 和 `corpus/cJSON.h` 放好后执行：

```powershell
cargo test --test driver compiles_real_cjson_parser_and_printer -- --nocapture
```

`cargo test` 还覆盖 GCC/Clang 风格选项、多文件编译、`-include`、COFF unwind 信息、
深链表达式防爆栈等。

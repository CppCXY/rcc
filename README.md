# rcc

用 Rust 实现的实验性 C 编译器，目标为 **Windows x86-64 / MSVC ABI**。
C 源码由 `rcc` 自己完成预处理、解析、类型检查、IR 降低和代码生成；它不调用
Clang、GCC 或 MSVC `cl` 来编译或预处理代码，也不调用 Clang/GCC 的链接驱动。

rcc 对外把自己伪装成一个 GCC 风格的编译器：预定义 `__GNUC__` 等宏、支持
GCC 风格命令行，并用自己实现的 `__has_*` 查询回答源码头文件的问题。系统 C
头文件和库仍来自本机安装的 Visual Studio / Windows SDK，通过 `cpp_toolchain`
的布局发现逻辑定位，不随 rcc 分发 GCC 头文件。

## 架构

```
src/
  frontend/      预处理与解析
  gcc/           模拟的 GCC 预定义宏环境和 __has_* 查询
  toolchain/     通过 cpp_toolchain 定位 MSVC 头文件、库目录和工具集目录
  lower/         语义检查、CST 直接降低并写入 arena HIR
  ir/            持久 HIR 与类型 arena
  backend/       Backend trait 与 Cranelift 实现
  linker/        直接构造并调用发现的链接器
  driver/        GCC 风格命令行、编译编排
```

- **frontend**：直接使用 `cpp_toolchain` 的底层预处理接口（宏、条件编译、
  `cook`），自行递归展开 `#include`、维护 include 栈和 `#pragma once`，并生成
  “预处理文本偏移 -> 源文件与源码位置”的映射。解析器是 `cpp_parser`，使用
  GNU 方言。系统的 UCRT 头文件需要 `_NO_CRT_STDIO_INLINE` 和 `__pragma(...)`
  兼容处理，这两者属于 Windows 头文件适配，不是从其他编译器探测来的宏。
- **gcc**：只要编译期间遇到 `__GNUC__`、`__GNUC_MINOR__`、`__VERSION__`、
  Windows x64 目标宏、C 标准版本宏、GCC 的整数类型/极限/宽度宏，都由这里自行
  生成。`__has_builtin`/`__has_attribute` 等由 `GccFeatures` 回答；它只声称支持
  rcc 自己实现的子集，避免让头文件走入尚未实现的编译器特性。
  为消费 UCRT 头文件，宏环境保留 `_M_X64`/`_M_AMD64` 这类 Windows SDK 会检查的
  目标平台拼写，但有意不定义 `_MSC_VER`：编译器身份仍是 GCC，而不是 MSVC。
- **toolchain**：通过 `cpp_toolchain` 的 MSVC/Windows SDK 布局发现逻辑查找
  系统头目录、x64 库目录和工具集目录。这条路径读取 `INCLUDE`/`LIB`、查询已安装的
  Visual Studio 与 SDK，不执行任何 C 编译器。
- **lower**：lowering 直接把类型驻留为 `TypeId`、把表达式和语句追加到
  `Program::exprs`/`Program::stmts`，子节点立即用 `ExprId`/`StmtId` 连接；不存在
  内部递归构造树，也没有后续展平步骤。CST 的提升过程仍是递归遍历，因此编译工作
  在预留 128 MiB 栈空间的 worker 线程中执行，以防极深源码耗尽默认线程栈。
- **ir**：最终 HIR 全部使用 arena（连续 `Vec` + 索引 ID）：
  - 类型按结构哈希驻留到 `TypeTable`，表达式/语句/局部/全局通过 `TypeId` 引用；
  - 表达式在 `Program::exprs` 中，通过 `ExprId` 引用子表达式；
  - 语句在 `Program::stmts` 中，通过 `StmtId` 引用子语句与函数体。
  递归边不再使用 `Box` 指针，克隆、释放和遍历都是浅层的。
- **backend**：`backend::Backend` trait 只依赖 arena HIR 与源位置映射，返回目标文件
  字节。当前实现 `CraneliftBackend`（COFF、`.pdata`/`.xdata` unwind 信息）；
  驱动层不依赖 Cranelift 的具体 API，后续可以替换或增加 LLVM、自研机器码等后端。
- **linker**：rcc 自己发现链接器并构造命令行，默认使用工具集里的 MSVC
  `link.exe`（`lld-link.exe` 接受相同参数形状），直接传入目标文件和库路径，不再
  经过 `clang -fuse-ld=link` 之类的编译器驱动。`RCC_LINKER` 可以覆盖链接器。
  `-S` 使用的 `dumpbin.exe` 同样从工具集目录中发现，不依赖 LLVM/Clang。
- **driver**：解析 GCC 风格选项，支持多源文件、编译/预处理/仅语法检查、
  目标文件与已有 `.obj`/`.lib` 混合链接。

## 环境和构建

需要 Rust、Visual Studio 的 C/C++ 生成工具以及 Windows SDK（含 UCRT）。
**不需要安装 Clang、LLVM 或 GCC**：编辑器工具只由 rcc 自己用来查看系统头文件
和库，编译和链接过程都没有外部 C 编译器参与。可以用 `RCC_LINKER` 指定
`link.exe`/`lld-link.exe`，用 `RCC_DUMPBIN` 指定 `-S` 使用的 `dumpbin.exe`。

```powershell
cargo build --release
cargo test
```

系统头文件不随项目分发。rcc 通过 `cpp_toolchain` 定位本机的 Visual Studio
工具集 include、Windows SDK 的 ucrt/shared/um 等目录；在标准库头展开时使用
`_NO_CRT_STDIO_INLINE` 并链接 `legacy_stdio_definitions.lib`，以避开 rcc 不编译的
UCRT 内联包装函数。测试里包含一个把 `PATH` 置空（并移除 `CC`/`CXX`）后完成
编译、链接和运行的用例，用来证明 rcc 没有偷偷调用外部编译器。

## 命令行

对外接口按 GCC 的常用拼写设计：

```powershell
rcc examples\hello.c -o hello.exe
rcc examples\hello.c -c -o hello.obj
rcc hello.obj -o hello.exe
rcc -E -I include -DFEATURE=1 -std=c17 source.c -o source.i
rcc -S source.c -o source.s
rcc -fsyntax-only source.c
```

已支持的主要选项：

- 模式：`-c`、`-E`、`-S`（当前输出的是用 MSVC `dumpbin /DISASM` 生成的 rcc
  目标文件反汇编清单）、`-fsyntax-only`、`-o`
- 预处理：`-I`、`-isystem`、`-D`、`-U`、`-include`、`-std=c89/c99/c11/c17/c23`
- 目标/优化：`-m64`、`-O0/-O1/-O2/-O3/-Os/-Oz/-Og`（映射到 Cranelift 优化等级）
- 诊断：`-Wall`、`-Wextra`、`-Werror`、`-w` 及一般 `-W*`（目前只有 `#warning`
  会实际产生警告）
- 链接：`-l`、`-L`、`-Wl,`、`-Xlinker`、`-shared`、`-static`；这些选项由 rcc
  自己转换成 MSVC 链接器参数，不经过 Clang/GCC 驱动
- 兼容性透传：`-g*`、`-f*`、`-pthread`、`-x c`、`--target=...`
- 信息：`-h`、`--help`、`--version`

`-Wl,` 后的参数会原样交给发现的链接器；例如 `-Wl,/SUBSYSTEM:CONSOLE`。
未知的编译器选项会明确报错而不是静默忽略。多个源文件可以用 `-c` 一次编译
（每个源文件生成一个 `.obj`），也可以与已有的 `.obj`/`.lib` 一起交给链接模式。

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
- 少量编译器内建：`__builtin_expect`、`__builtin_fpclassify`、`__builtin_nan[l]`/
  `__builtin_inf[l]`/`__builtin_huge_val[l]`；`__has_builtin` 只对这些内建回答“是”
- 常见 Windows/MSVC 声明装饰：`__declspec(...)`、`__cdecl`/`__stdcall` 等
  （x64 下调用约定等价）

明确的限制（会在编译期报错，而不是交给其他编译器代编）：

- 尚不支持按值传递/返回结构体或联合、位域、变长数组、可变参数函数定义
  （`int f(int n, ...) { ... }`）、`_Complex`、宽字符串、C11 `_Generic`、
  `thread_local`；`long double` 目前按 `double` 降低
- 系统头文件中的 `inline`/`__inline` 函数定义会被跳过，调用它们会报未声明或链接失败
- 不实现完整 C 语义诊断（如所有未定义行为、完整原型兼容性检查）；解析/类型错误
  会报告首个错误及源文件行列
- `#pragma pack` 等打包布局不生效（按自然对齐布局）；`#line` 不影响诊断位置；
  预处理对 `#include MACRO` 只支持简单对象宏展开
- `-g` 只接受不生成 DWARF/CodeView 调试信息；`-S` 输出是 `dumpbin` 的反汇编清单，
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

`cargo test` 还覆盖模拟 GCC 宏环境、无外部编译器 PATH 的编译链接、GCC 风格选项、
多文件编译、`-include`、COFF unwind 信息、深链表达式防爆栈等。

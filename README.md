# rcc

用 Rust 实现的实验性 C 编译器，支持 **Windows x86-64 / MSVC ABI** 与
**Linux x86-64 / System V ABI**。C 源码由 `rcc` 自己完成预处理、解析、类型检查、
IR 降低和代码生成；它不调用 Clang、GCC 或 MSVC `cl` 来编译或预处理代码，也不
调用 Clang/GCC 的链接驱动。

rcc 对外把自己伪装成一个 GCC 风格的编译器：预定义 `__GNUC__` 等宏、支持
GCC 风格命令行，并用自己实现的 `__has_*` 查询回答源码头文件的问题。系统 C
头文件和库来自本机安装：Windows 使用 Visual Studio / Windows SDK，Linux 使用
系统 libc、内核 UAPI 头文件以及 GCC/Clang 的编译器内置头目录；它们都不随 rcc
分发。

## 架构

```
src/
  compiler_env/  编译器身份模拟（GCC 宏环境与 __has_* 查询）
  platform/      Platform trait、Windows x64 与 Linux x64 实现
  frontend/      预处理与解析
  lower/         语义检查、CST 直接降低并写入 arena HIR
  ir/            持久 HIR 与类型 arena
  backend/       Backend trait、Cranelift 实现与 ABI 计划层
  driver/        GCC 风格命令行、编译编排
```

- **frontend**：直接使用 `cpp_toolchain` 的底层预处理接口（宏、条件编译、
  `cook`），自行递归展开 `#include`、维护 include 栈和 `#pragma once`，并生成
  “预处理文本偏移 -> 源文件与源码位置”的映射。解析器是 `cpp_parser`，使用
  GNU 方言。Windows 系统头需要的 `_NO_CRT_STDIO_INLINE`、`__pragma(...)` 由
  Windows 平台层提供；Linux 的 `__linux__`、`__unix__`、`__ELF__` 等由 Linux
  平台层提供。
- **compiler_env**：`CompilerEnvironment` trait 抽象“编译器身份”。当前
  `GccEnvironment` 生成 `__GNUC__`、`__GNUC_MINOR__`、`__VERSION__`、C 标准版本、
  目标架构/数据模型宏、整数与浮点类型极限宏（`<float.h>` 和 `<limits.h>` 使用），
  并通过 `GccFeatures` 回答 `__has_builtin`/`__has_attribute` 等查询。它只声称
  支持 rcc 自己实现的子集。目标事实来自 `TargetSpec`；以后增加 Clang/MSVC 等
  模拟只需增加新的 `CompilerEnvironment` 实现。
- **platform**：`Platform` trait 统一抽象平台差异：
  `target`（目标三元组、架构、OS、ABI 尺寸与数据模型）、`target_macros`（OS/ABI
  与系统头兼容宏）、`include_paths`、`link`、`disassemble`、默认目标文件扩展名和
  默认可执行文件名。
  - `platform/windows` 通过 `cpp_toolchain` 的 MSVC/Windows SDK 布局发现逻辑查找
    系统头、x64 库目录和工具集目录，读取 `INCLUDE`/`LIB`，不执行任何 C 编译器；
    链接器由平台层自行发现并直接调用。
  - `platform/linux` 不调用 gcc/cc 打印搜索路径，而是直接扫描标准目录中的
    GCC/Clang 内置头目录、multiarch 头目录、CRT、动态加载器和库目录；它自行
    调用 GNU ld 或 lld，不经过 GCC/Clang 链接驱动。
- **lower**：lowering 直接把类型驻留为 `TypeId`、把表达式和语句追加到
  `Program::exprs`/`Program::stmts`，子节点立即用 `ExprId`/`StmtId` 连接；不存在
  内部递归构造树，也没有后续展平步骤。CST 的提升过程仍是递归遍历，因此编译工作
  在预留 128 MiB 栈空间的 worker 线程中执行，以防极深源码耗尽默认线程栈。
- **ir**：最终 HIR 全部使用 arena（连续 `Vec` + 索引 ID）：
  - 类型按结构哈希驻留到 `TypeTable`，表达式/语句/局部/全局通过 `TypeId` 引用；
    类型布局由目标的 `DataModel` 决定（LP64/LLP64、char 符号性、`long double`
    格式等）；
  - 表达式在 `Program::exprs` 中，通过 `ExprId` 引用子表达式；
  - 语句在 `Program::stmts` 中，通过 `StmtId` 引用子语句与函数体。
  递归边不再使用 `Box` 指针，克隆、释放和遍历都是浅层的。
- **backend**：`backend::Backend` trait 只依赖 arena HIR 与源位置映射，返回目标
  文件字节。当前实现 `CraneliftBackend`，目标三元组、ABI 与 unwind 策略由平台层
  传入。`backend/abi` 把调用约定抽象成参数/返回计划；当前实现 Windows x64
  （COFF、`.pdata`/`.xdata`）和 System V x64（ELF、`.eh_frame`、变参 `%al`、
  `va_list` 寄存器保存区）。驱动层不依赖 Cranelift 的具体 API，后续可以替换或
  增加 LLVM、自研机器码等后端。
  当前通用代码生成优化包括：已知非变参函数的直接调用（导入函数使用
  PC-relative 重定位）、密集 `switch` 的跳转表、非取地址标量局部变量的
  SSA/寄存器化，以及 computed goto 的共享分派块和只读静态 label 地址表的
  按索引直接分派。`backend/cranelift/` 按入口、函数、表达式、语句、内存、
  标量运算、调用、变参和语义分析拆分为单目录多文件；`const`/`volatile`/
  `restrict` 等限定符在 `ir` 类型表中建模，并在 lowering 中传播到访问。
- **优化分层**：目前不设单独的 `opt/` 目录；Cranelift 已承担通用 SSA、GVN、
  LICM 和寄存器分配，rcc 自己负责 HIR/ABI 相关的 lowering 优化。等出现多个
  目标无关的 HIR 变换（例如内联、常量折叠、CFG 化简）时，再引入 `src/opt/`
  和 pass manager。针对单个 case 的规则应放进对应的 lowering 或 pass 模块，
  不应积累成一个无边界的 “optimization” 目录。
- **driver**：解析 GCC 风格选项，支持多源文件、编译/预处理/仅语法检查、目标文件
  与已有 `.obj`/`.lib`（Windows）或 `.o`/`.a`（Linux）混合链接。

Windows 与 Linux x86-64 已接入 `platform::current`；macOS arm64 目前只有
`TargetSpec`/数据模型常量，ABI 与平台层尚未实现。

## 平台细节

### Windows x86-64

- 目标三元组 `x86_64-pc-windows-msvc`，COFF 对象，`long` 为 32 位，`long double`
  与 `double` 相同。
- ABI：小聚合（1/2/4/8 字节）按值放在通用寄存器/返回寄存器；更大的聚合按引用
  传递或经隐藏返回指针返回。变参函数定义、`__builtin_va_*`、`setjmp` 需要的
  隐藏栈指针参数及 `.pdata`/`.xdata` unwind 信息均已实现。
- 系统头与库来自 Visual Studio / Windows SDK；rcc 使用与 GCC 兼容的内建属性
  和平台宏（如 `_NO_CRT_STDIO_INLINE`）避开不支持的 UCRT 内联包装函数。

### Linux x86-64

- 目标三元组 `x86_64-unknown-linux-gnu`，ELF 对象，LP64，`long double` 在数据
  模型中为 16 字节 x87 extended。
- ABI：聚合按至多两个八字节分类为 INTEGER/SSE；寄存器够用就全部放入对应寄存器，
  任何一个所需寄存器不足则整个参数进栈；大于 16 字节、未对齐或含 x87
  `long double` 的聚合走 MEMORY。大聚合参数在栈上按值复制，大聚合返回使用
  sret 隐藏指针。变参调用生成 raw thunk 设置 `%al`，变参定义保存 GP/XMM
  寄存器区，`va_start`/`va_arg`/`va_end`/`va_copy` 使用 System V 的 24 字节
  `__va_list_tag` 语义。
- 通过 `cranelift-object` 输出 `.eh_frame`，默认保留帧指针；不使用 Windows 的
  `setjmp` 隐藏参数，Linux 下 `setjmp`/`longjmp` 是按普通 libc 调用处理的。
- 头文件发现会扫描 `usr/lib/gcc/<x86_64-triple>/<version>/include`、
  `usr/lib/gcc/.../include-fixed`、`usr/local/include`、
  `usr/include/x86_64-linux-gnu`、`usr/include` 等位置，找不到 GCC 内置头时尝试
  Clang 的 resource include 目录。`RCC_SYSROOT` 可把这些搜索放到另一个根目录；
  `RCC_INCLUDE_PATH`、`CPATH`、`C_INCLUDE_PATH` 也会被参考。
- 默认直接调用 `ld`，找不到时依次尝试 `ld.lld`、`ld.gold`、`ld.bfd`；可用
  `RCC_LINKER` 覆盖。链接器参数由 rcc 自己组织：可执行文件使用
  `crt1.o`/`crti.o`、对象文件、`-lc`、`crtn.o`，静态链接时在找到
  `libgcc.a`/`libgcc_eh.a` 的情况下补上 libgcc 与分组搜索。
- `-S` 使用 `objdump`（或 `llvm-objdump`），可用 `RCC_OBJDUMP` 指定。
- Linux 系统头声明兼容：系统头中常见的 TS 18661-3 浮点拼写（如 `_Float32`、
  `_Float64`、`_Float32x`、`_Float64x`、`_Float128`）会映射到 rcc 现有的浮点
  类型，以便 glibc 头文件可被解析；这不代表 `_Float128` 或 x87 值具有完整代码
  生成支持（见限制）。

## 环境和构建

需要 Rust。

- Windows：需要 Visual Studio 的 C/C++ 生成工具和 Windows SDK（含 UCRT）。
- Linux：需要 libc 开发头（例如 Debian/Ubuntu 的 `libc6-dev`）、Linux UAPI 头
  （`linux-libc-dev`）、GCC 或 Clang 的编译器内置头目录，以及 binutils 或 lld
  提供的 `ld`；`-S` 需要 `objdump` 或 `llvm-objdump`。静态链接还需要 GCC 的
  `libgcc.a`/`libgcc_eh.a`（通常由 GCC 开发包提供）。

**rcc 不调用这些 C 编译器来进行编译或链接，也不使用 Clang/GCC 链接驱动**；
它只读取它们安装的头文件和库、直接调用链接器/反汇编器。

```powershell
cargo build --release
cargo test
```

Windows 上系统头路径由 `cpp_toolchain` 的布局发现提供，头展开时使用
`_NO_CRT_STDIO_INLINE` 并链接 `legacy_stdio_definitions.lib`，以避开 rcc 不编译的
UCRT 内联包装函数。测试里包含一个把 `PATH` 置空（并移除 `CC`/`CXX`）后完成
编译、链接和运行的用例，用来证明 rcc 没有偷偷调用外部编译器。

Linux 上可以这样编译并运行：

```sh
cargo build --release
./target/release/rcc hello.c -o hello
./hello
```

测试环境如果提供 Linux sysroot，可以额外运行真实头文件/Lua 源文件的离线校验
（这些是可选测试，默认忽略）：

```sh
RCC_TEST_LINUX_SYSROOT=/path/to/sysroot \
RCC_TEST_GCC_INCLUDE=/path/to/sysroot/usr/lib/gcc/x86_64-linux-gnu/12/include \
RCC_TEST_LUA_SRC=/path/to/lua-5.5.0/src \
cargo test -- --ignored
```

这些测试在非 Linux 主机上也能验证 System V ABI 的 ELF 对象生成。
若额外设置 `RCC_TEST_LUA_OBJECT_DIR=/path/to/objects`，Lua 测试会把每个目标文件
保存到该目录，便于手工用 Linux 链接器复核链接结果。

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

Linux 下相同用法生成 `a.out` 或 `.o`：

```sh
rcc hello.c -o hello
rcc hello.c -c -o hello.o
rcc hello.o -o hello
```

已支持的主要选项：

- 模式：`-c`、`-E`、`-S`（用平台反汇编器生成 rcc 目标文件的反汇编清单）、
  `-fsyntax-only`、`-o`
- 预处理：`-I`、`-isystem`、`-D`、`-U`、`-include`、`-std=c89/c99/c11/c17/c23`
- 目标/优化：`-m64`、`-O0/-O1/-O2/-O3/-Os/-Oz/-Og`（映射到 Cranelift 优化等级）
- 诊断：`-Wall`、`-Wextra`、`-Werror`、`-w` 及一般 `-W*`（目前只有 `#warning`
  会实际产生警告）
- 链接：`-l`、`-L`、`-Wl,`、`-Xlinker`、`-static`；`-shared` 在 Windows 上
  可用，Linux 上暂不支持（见限制）
- 兼容性透传：`-g*`、`-f*`、`-pthread`、`-x c`、`--target=...`
- 信息：`-h`、`--help`、`--version`

`-Wl,` 后的参数会原样交给发现的链接器；例如 Windows 上的
`-Wl,/SUBSYSTEM:CONSOLE` 或 Linux 上的 `-Wl,-rpath,/opt/lib`。未知的编译器选项
会明确报错而不是静默忽略。多个源文件可以用 `-c` 一次编译（每个源文件生成一个
目标文件），也可以与已有目标文件/库一起交给链接模式。

## 当前 C 支持范围

已经覆盖 cJSON 这类真实 C 程序所需的核心子集：

- 类型：`void`、`_Bool`、`char`/`signed char`/`unsigned char`、`short`、`int`、
  `long`（Windows 下 32 位，Linux 下 64 位）、`long long`、`float`、`double`、
  指针、数组、结构体、联合、枚举、typedef、函数指针
- 声明：全局变量（含函数指针/字符串/聚合初始化与重定位）、`extern`/`static`、
  块内 `static`/`extern`、局部变量、聚合/数组初始化（含字符串和常见指定初始化器）
- 表达式：整数/浮点/字符/字符串字面量、全部常见算术/位运算/比较/逻辑运算、
  短路的 `&&`/`||`、条件运算符、逗号、赋值与复合赋值、前后缀 `++`/`--`、
  `sizeof`/`_Alignof`、显式/隐式数值转换、指针算术与下标、`->`/`.`
- 语句：块、`if/else`、`while`、`do/while`、`for`、`switch/case/default`（含贯穿）、
  `break`、`continue`、`goto`/标签、声明与返回
- 函数与 ABI：
  - 普通/递归函数、间接调用、函数指针和计算跳转
  - Windows x64：结构体/联合按值传递与返回、变参函数定义、`printf`/`sprintf`
    等 UCRT 变参调用和 GCC 风格 `__builtin_va_*`
  - Linux x64：System V INTEGER/SSE 分类、寄存器不足时整对象进栈、栈上聚合的
    16 字节对齐填充、sret、变参 `%al`、`__va_list_tag` 寄存器保存区/溢出区、
    `__builtin_va_*` 和 `.eh_frame`
- 少量编译器内建：`__builtin_expect`、`__builtin_fpclassify`、`__builtin_nan[l]`/
  `__builtin_inf[l]`/`__builtin_huge_val[l]`、`__builtin_offsetof`、
  `__builtin_va_start`/`__builtin_va_arg`/`__builtin_va_end`/`__builtin_va_copy`；
  `__has_builtin` 只对这些内建回答“是”
- 常见 Windows/MSVC 声明装饰：`__declspec(...)`、`__cdecl`/`__stdcall` 等
  （x64 下调用约定等价）

明确的限制（会在编译期报错，而不是交给其他编译器代编）：

- x87 `long double` 的标量代码生成尚未实现：在 System V/Linux 目标上，
  `long double` 的函数定义、调用和 `va_arg` 会明确报错；只声明未调用的系统头
  函数可以用占位签名导入。含 `long double` 的聚合参数按 MEMORY 传递，但作为
  返回值时需要 x87 `st0`，这种返回类型的定义/调用目前也会明确报错。Windows
  目标的 `long double` 按 8 字节 `double` 实现。
- Linux 头文件中的 `_Float128`/`__float128` 仅为解析声明而映射到占位类型，
  不能可靠求值；`_Float16`、`_Complex`、`__int128`、位域、变长数组、宽字符串、
  C11 `_Generic`、`thread_local` 尚未支持。
- Linux 目前只支持非 PIE 可执行文件和静态可执行文件；`-shared`、PIE 以及
  共享库所要求的 PIC/PC-relative `.eh_frame` 重定位尚未实现。`-fPIC` 等选项
  目前被接受但不改变代码生成。
- System V 下对齐要求超过 16 字节的栈上传值聚合暂不支持（会报错）。
- 系统头文件中的 `inline`/`__inline` 函数定义会被跳过，调用它们会报未声明或
  链接失败。
- 不实现完整 C 语义诊断（如所有未定义行为、完整原型兼容性检查）；解析/类型错误
  会报告首个错误及源文件行列。
- `#pragma pack` 等打包布局不生效（按自然对齐布局）；`#line` 不影响诊断位置；
  预处理对 `#include MACRO` 只支持简单对象宏展开。
- `const`/`volatile`/`restrict` 限定符已进入类型模型并传播到对象、指针、成员和
  内存访问；`volatile` 局部变量不做 SSA 提升，访问使用 volatile 内存标志，对只读
  左值的赋值和自增会报错。C11 `_Atomic` 尚未实现，声明会明确报错；完整 const
  正确性诊断仍不完整。
- `-g` 只接受不生成 DWARF/CodeView 调试信息；`-S` 输出是平台反汇编器的清单，
  不是可重新汇编的 GCC 汇编文本。
- Apple AArch64（macOS arm64）只有目标数据模型常量，ABI/平台/unwind 尚未实现。

## 验收：真实 cJSON 1.7.18

cJSON 1.7.18 只作为本地验收语料，**不进入仓库**。需要复现时，把上游
`cJSON.c`、`cJSON.h` 放到被 `.gitignore` 忽略的 `corpus/` 目录；Windows 集成测试
会自动用内嵌的冒烟程序编译完整 cJSON（约 2,700 行），验证对象/数组/数字/布尔/空值
解析、`cJSON_PrintUnformatted` 往返、`cJSON_CreateObject`/`cJSON_Add*`/
`cJSON_Duplicate` 以及构造结果的严格字符串比较。缺少本地语料时该测试会明确跳过，
其余集成测试照常运行。本地把 `corpus/cJSON.c` 和 `corpus/cJSON.h` 放好后执行：

```powershell
cargo test --test driver compiles_real_cjson_parser_and_printer -- --nocapture
```

`cargo test` 还覆盖模拟 GCC 宏环境、无外部编译器 PATH 的编译链接、GCC 风格选项、
多文件编译、`-include`、Windows COFF unwind、深链表达式防爆栈、System V ABI
参数/返回/变参计划，以及在 Windows 上生成 Linux ELF/`.eh_frame`/raw thunk 的
对象测试。`tests/driver.rs` 以 Windows 为目标（用于链接并运行 MSVC 程序）；
Linux 实机运行需要用户在 Linux 主机上实际链接后验证，系统头 fixture 与 Lua
Linux 源文件测试是跨主机可运行的离线校验。

## 开发与 CI

提交前在本地运行与 CI 相同的检查：

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

GitHub Actions 包含两个工作流：

- `.github/workflows/ci.yml`：检查格式，并在 Ubuntu 与 Windows x64 上运行严格
  Clippy（`-D warnings`）和完整测试。
- `.github/workflows/build.yml`：在手动触发或推送 `v*` tag 时，为 Windows x64
  和 Linux x64 构建 release 二进制，并上传 `rcc-windows-x64` /
  `rcc-linux-x64` artifact。

//! Target facts shared by the compiler environment and the code generator.
//!
//! A platform implementation describes its target here once. Compiler
//! environments use the ABI sizes and operating system to simulate their
//! predefined macros; the driver passes the triple and unwind choice to the
//! backend; the future type system can consume the same data instead of
//! hard-coding one data model.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Architecture {
    X86_64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperatingSystem {
    Windows,
}

/// C calling convention and object-level ABI family for the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbiKind {
    WindowsX64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Endianness {
    Little,
    Big,
}

/// Data model and ABI facts for the compilation target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TargetSpec {
    pub triple: &'static str,
    pub architecture: Architecture,
    pub operating_system: OperatingSystem,
    pub abi: AbiKind,
    pub endianness: Endianness,
    pub char_bytes: u8,
    pub short_bytes: u8,
    pub int_bytes: u8,
    pub long_bytes: u8,
    pub long_long_bytes: u8,
    pub float_bytes: u8,
    pub double_bytes: u8,
    pub long_double_bytes: u8,
    pub pointer_bytes: u8,
    pub wchar_bytes: u8,
    pub wint_bytes: u8,
    pub char_signed: bool,
    pub wchar_signed: bool,
    pub wint_signed: bool,
    pub wchar_type: &'static str,
    pub wint_type: &'static str,
}

impl TargetSpec {
    /// The only target implemented so far: Windows x64 with the MSVC ABI and
    /// the UCRT data model.
    pub const WINDOWS_X64_MSVC: Self = Self {
        triple: "x86_64-pc-windows-msvc",
        architecture: Architecture::X86_64,
        operating_system: OperatingSystem::Windows,
        abi: AbiKind::WindowsX64,
        endianness: Endianness::Little,
        char_bytes: 1,
        short_bytes: 2,
        int_bytes: 4,
        long_bytes: 4,
        long_long_bytes: 8,
        float_bytes: 4,
        double_bytes: 8,
        // rcc currently lowers long double as double.
        long_double_bytes: 8,
        pointer_bytes: 8,
        wchar_bytes: 2,
        wint_bytes: 2,
        char_signed: true,
        wchar_signed: false,
        wint_signed: false,
        wchar_type: "short unsigned int",
        wint_type: "short unsigned int",
    };
}

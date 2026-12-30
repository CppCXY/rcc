//! Target facts shared by the compiler environment and the code generator.
//!
//! A platform implementation describes its target here once. Compiler
//! environments use the ABI sizes and operating system to simulate their
//! predefined macros; the driver passes the triple and unwind choice to the
//! backend; the type system consumes the same data instead of hard-coding
//! one data model.

#![allow(dead_code)]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Architecture {
    X86_64,
    AArch64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperatingSystem {
    Windows,
    Linux,
    MacOs,
}

/// C calling convention and object-level ABI family for the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbiKind {
    WindowsX64,
    SystemVX64,
    AppleAArch64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Endianness {
    Little,
    Big,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LongDoubleFormat {
    /// `long double` has the same representation as `double`.
    Double,
    /// x87 80-bit extended precision, padded to 16 bytes on x86-64.
    X87Extended,
}

/// Scalar data layout used by the type table and ABI classifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DataModel {
    pub char_bytes: u8,
    pub char_align: u8,
    pub short_bytes: u8,
    pub short_align: u8,
    pub int_bytes: u8,
    pub int_align: u8,
    pub long_bytes: u8,
    pub long_align: u8,
    pub long_long_bytes: u8,
    pub long_long_align: u8,
    pub float_bytes: u8,
    pub float_align: u8,
    pub double_bytes: u8,
    pub double_align: u8,
    pub long_double_bytes: u8,
    pub long_double_align: u8,
    pub pointer_bytes: u8,
    pub pointer_align: u8,
    pub char_signed: bool,
    pub long_double_format: LongDoubleFormat,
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
    pub long_double_format: LongDoubleFormat,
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
    /// Windows x64 with the MSVC ABI and the UCRT data model.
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
        long_double_bytes: 8,
        long_double_format: LongDoubleFormat::Double,
        pointer_bytes: 8,
        wchar_bytes: 2,
        wint_bytes: 2,
        char_signed: true,
        wchar_signed: false,
        wint_signed: false,
        wchar_type: "short unsigned int",
        wint_type: "short unsigned int",
    };

    /// Linux x86-64 with the System V ABI (LP64, x87 long double).
    pub const LINUX_X64_GNU: Self = Self {
        triple: "x86_64-unknown-linux-gnu",
        architecture: Architecture::X86_64,
        operating_system: OperatingSystem::Linux,
        abi: AbiKind::SystemVX64,
        endianness: Endianness::Little,
        char_bytes: 1,
        short_bytes: 2,
        int_bytes: 4,
        long_bytes: 8,
        long_long_bytes: 8,
        float_bytes: 4,
        double_bytes: 8,
        long_double_bytes: 16,
        long_double_format: LongDoubleFormat::X87Extended,
        pointer_bytes: 8,
        wchar_bytes: 4,
        wint_bytes: 4,
        char_signed: true,
        wchar_signed: true,
        wint_signed: false,
        wchar_type: "int",
        wint_type: "unsigned int",
    };

    /// macOS arm64 with the Apple AArch64 ABI (LP64).
    pub const MACOS_ARM64: Self = Self {
        triple: "aarch64-apple-darwin",
        architecture: Architecture::AArch64,
        operating_system: OperatingSystem::MacOs,
        abi: AbiKind::AppleAArch64,
        endianness: Endianness::Little,
        char_bytes: 1,
        short_bytes: 2,
        int_bytes: 4,
        long_bytes: 8,
        long_long_bytes: 8,
        float_bytes: 4,
        double_bytes: 8,
        long_double_bytes: 8,
        long_double_format: LongDoubleFormat::Double,
        pointer_bytes: 8,
        wchar_bytes: 4,
        wint_bytes: 4,
        char_signed: true,
        wchar_signed: true,
        wint_signed: false,
        wchar_type: "int",
        wint_type: "unsigned int",
    };

    pub const fn data_model(&self) -> DataModel {
        DataModel {
            char_bytes: self.char_bytes,
            char_align: self.char_bytes,
            short_bytes: self.short_bytes,
            short_align: self.short_bytes,
            int_bytes: self.int_bytes,
            int_align: self.int_bytes,
            long_bytes: self.long_bytes,
            long_align: self.long_bytes,
            long_long_bytes: self.long_long_bytes,
            long_long_align: self.long_long_bytes,
            float_bytes: self.float_bytes,
            float_align: self.float_bytes,
            double_bytes: self.double_bytes,
            double_align: self.double_bytes,
            long_double_bytes: self.long_double_bytes,
            long_double_align: self.long_double_bytes,
            pointer_bytes: self.pointer_bytes,
            pointer_align: self.pointer_bytes,
            char_signed: self.char_signed,
            long_double_format: self.long_double_format,
        }
    }
}

//! M68000 disassembler.
//!
//! Decodes raw bytes into human-readable M68K mnemonics.
//! Shares opcode decoding logic that the CPU will later reuse.
//!
//! Usage:
//!   let result = disassemble(bytes, base_addr);
//!   println!("{:06X}  {}", result.addr, result.text);

pub mod decode;
pub mod fmt;

pub use decode::{disassemble, DisasmResult};

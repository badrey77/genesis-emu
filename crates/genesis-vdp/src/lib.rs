//! Genesis VDP (Video Display Processor) — Milestone 3
//!
//! Memory layout:
//!   VRAM   64 KB — tile patterns + nametables + sprite table
//!   CRAM  128 B  — 64 × 9-bit colours (stored as 16-bit)
//!   VSRAM  80 B  — 40 × 16-bit vertical scroll values
//!
//! Register map (32 registers, write-only):
//!   R0  mode 1 (H-interrupt enable, etc.)
//!   R1  mode 2 (display enable, VBlank interrupt, DMA enable, V28/V30)
//!   R2  plane A nametable base  (bits[5:3] × 0x2000)
//!   R3  window nametable base
//!   R4  plane B nametable base  (bits[2:0] × 0x2000)
//!   R5  sprite table base
//!   R7  background colour (palette/index)
//!   R10 H-interrupt counter
//!   R11 mode 3 (V-scroll mode, H-scroll mode)
//!   R12 mode 4 (H40/H32, shadow/highlight, interlace)
//!   R13 H-scroll table base
//!   R15 auto-increment
//!   R16 scroll size (H and V)
//!   R17 window H position
//!   R18 window V position
//!   R19/R20 DMA length
//!   R21/R22/R23 DMA source

pub mod registers;
pub mod vram;
pub mod render;
pub mod dma;

pub use registers::VdpRegisters;
pub use vram::{Vram, Cram, Vsram};
pub use render::Vdp;

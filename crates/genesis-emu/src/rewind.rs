//! Rewind history: a memory-bounded stack of byte snapshots.
//!
//! Only the newest snapshot is stored whole. Every older one is a delta against
//! its *newer* neighbour, so popping walks back one delta at a time, and the
//! oldest entry can always be evicted because nothing depends on it. No
//! keyframes are needed.
//!
//! Delta format: varint length of the older snapshot, then repeated
//! (varint unchanged bytes, varint changed bytes, changed bytes XORed).
//! Anything after the last run is unchanged. The shorter snapshot counts as
//! zero-padded when the sizes differ.

use std::borrow::Cow;
use std::collections::VecDeque;

/// Bookkeeping charged per delta: its deque slot (twice, for the deque's growth
/// slack) and an allocator header.
const ENTRY_OVERHEAD: usize = 2 * std::mem::size_of::<Box<[u8]>>() + 16;

/// Unchanged bytes needed to end a changed run; shorter gaps cost more to
/// describe than to copy.
const MIN_GAP: usize = 4;

pub(crate) struct RewindBuffer {
    newest: Option<Vec<u8>>,
    /// Oldest first.
    deltas: VecDeque<Box<[u8]>>,
    delta_bytes: usize,
    budget: usize,
    scratch: Vec<u8>,
}

impl RewindBuffer {
    /// `budget` limits the memory held by all stored snapshots, in bytes.
    pub(crate) fn new(budget: usize) -> Self {
        RewindBuffer {
            newest: None,
            deltas: VecDeque::new(),
            delta_bytes: 0,
            budget,
            scratch: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.deltas.len() + usize::from(self.newest.is_some())
    }

    /// Bytes charged against the budget.
    pub(crate) fn memory(&self) -> usize {
        self.newest.as_ref().map_or(0, Vec::capacity)
            + self.delta_bytes
            + self.deltas.len() * ENTRY_OVERHEAD
    }

    pub(crate) fn clear(&mut self) {
        self.newest = None;
        self.deltas.clear();
        self.delta_bytes = 0;
    }

    /// Add a snapshot, evicting the oldest ones to stay within the budget.
    /// A snapshot that cannot fit at all empties the buffer.
    pub(crate) fn push(&mut self, mut snapshot: Vec<u8>) {
        snapshot.shrink_to_fit();
        if snapshot.capacity() > self.budget {
            self.clear();
            return;
        }
        if let Some(older) = self.newest.take() {
            self.scratch.clear();
            encode(&older, &snapshot, &mut self.scratch);
            self.delta_bytes += self.scratch.len();
            self.deltas.push_back(self.scratch.as_slice().into());
        }
        self.newest = Some(snapshot);
        while self.memory() > self.budget {
            let Some(oldest) = self.deltas.pop_front() else { break };
            self.delta_bytes -= oldest.len();
        }
    }

    /// Remove and return the newest snapshot.
    pub(crate) fn pop(&mut self) -> Option<Vec<u8>> {
        let snapshot = self.newest.take()?;
        if let Some(delta) = self.deltas.pop_back() {
            self.delta_bytes -= delta.len();
            self.newest = Some(decode(&delta, &snapshot));
        }
        Some(snapshot)
    }

    /// Like `pop`, but the oldest snapshot stays, so rewinding stops there.
    pub(crate) fn step_back(&mut self) -> Option<Vec<u8>> {
        if self.deltas.is_empty() { self.newest.clone() } else { self.pop() }
    }
}

fn encode(older: &[u8], newer: &[u8], out: &mut Vec<u8>) {
    let len = older.len();
    let base: Cow<[u8]> = if newer.len() >= len {
        Cow::Borrowed(&newer[..len])
    } else {
        let mut padded = newer.to_vec();
        padded.resize(len, 0);
        Cow::Owned(padded)
    };

    put_varint(out, len);
    let mut pos = 0;
    loop {
        let start = next_difference(older, &base, pos);
        if start == len { return }
        // Extend over differing bytes until MIN_GAP equal ones in a row.
        let mut end = start + 1;
        let mut i = end;
        while i < len && i - end < MIN_GAP {
            if older[i] != base[i] { end = i + 1; }
            i += 1;
        }
        put_varint(out, start - pos);
        put_varint(out, end - start);
        out.extend(older[start..end].iter().zip(&base[start..end]).map(|(a, b)| a ^ b));
        pos = end;
    }
}

fn decode(delta: &[u8], newer: &[u8]) -> Vec<u8> {
    let mut rest = delta;
    let len = take_varint(&mut rest);
    let mut out = newer[..newer.len().min(len)].to_vec();
    out.resize(len, 0);
    let mut pos = 0;
    while !rest.is_empty() {
        pos += take_varint(&mut rest);
        let count = take_varint(&mut rest);
        let (changed, tail) = rest.split_at(count);
        for (byte, x) in out[pos..pos + count].iter_mut().zip(changed) { *byte ^= x; }
        pos += count;
        rest = tail;
    }
    out
}

/// Index of the first differing byte at or after `from`, or the length.
fn next_difference(a: &[u8], b: &[u8], from: usize) -> usize {
    const WORD: usize = 32;
    let (a, b) = (&a[from..], &b[from..]);
    let skip = a.chunks_exact(WORD).zip(b.chunks_exact(WORD))
        .take_while(|(x, y)| x == y)
        .count() * WORD;
    let rest = a[skip..].iter().zip(&b[skip..]).take_while(|(x, y)| x == y).count();
    from + skip + rest
}

fn put_varint(out: &mut Vec<u8>, mut value: usize) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Reads only what `put_varint` wrote in this process.
fn take_varint(data: &mut &[u8]) -> usize {
    let mut value = 0;
    let mut shift = 0;
    loop {
        let byte = data[0];
        *data = &data[1..];
        value |= usize::from(byte & 0x7F) << shift;
        if byte < 0x80 { return value }
        shift += 7;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// xorshift64, so tests need no dependency and are repeatable.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize { (self.next() % n as u64) as usize }
    }

    /// Popping must return exactly the last `len()` pushed snapshots.
    fn check_pops(buf: &mut RewindBuffer, pushed: &[Vec<u8>]) {
        for expected in pushed.iter().rev().take(buf.len()) {
            assert!(buf.pop().as_ref() == Some(expected));
        }
        assert_eq!((buf.pop(), buf.len(), buf.memory()), (None, 0, 0));
    }

    #[test]
    fn round_trip_with_differing_and_empty_sizes() {
        let snaps: Vec<Vec<u8>> = vec![
            vec![], vec![1, 2, 3], vec![1, 2, 3], vec![], vec![], vec![0; 100],
            vec![7; 40], (0..=255).collect(), vec![0], vec![9; 1000],
        ];
        let mut buf = RewindBuffer::new(1 << 20);
        for s in &snaps { buf.push(s.clone()); }
        assert_eq!(buf.len(), snaps.len());
        check_pops(&mut buf, &snaps);
    }

    #[test]
    fn randomized_round_trip_eviction_and_bound() {
        for seed in 1..=300u64 {
            let mut rng = Rng(seed * 0x9E37_79B9_7F4A_7C15);
            let budget = 500 + rng.below(20_000);
            let mut buf = RewindBuffer::new(budget);
            let mut current: Vec<u8> = (0..rng.below(2000)).map(|_| rng.next() as u8).collect();
            let mut kept: Vec<Vec<u8>> = Vec::new();
            for _ in 0..200 {
                match rng.below(10) {
                    0 => { let n = rng.below(3000); current.resize(n, rng.next() as u8); }
                    1 if !kept.is_empty() && buf.len() > 0 => {
                        assert!(buf.pop() == kept.pop());
                        continue;
                    }
                    _ => for _ in 0..rng.below(20) {
                        if current.is_empty() { break }
                        let at = rng.below(current.len());
                        let end = (at + rng.below(12)).min(current.len());
                        for b in &mut current[at..end] { *b = rng.next() as u8; }
                    }
                }
                buf.push(current.clone());
                kept.push(current.clone());
                assert!(buf.memory() <= budget);
                assert!(buf.len() <= kept.len());
            }
            check_pops(&mut buf, &kept);
        }
    }

    #[test]
    fn eviction_drops_the_oldest_only() {
        let snaps: Vec<Vec<u8>> = (0..500u32)
            .map(|i| (0..1000u32).map(|j| (i * 31 + j) as u8).collect())
            .collect();
        let mut buf = RewindBuffer::new(10_000);
        for s in &snaps { buf.push(s.clone()); }
        assert!((5..20).contains(&buf.len()), "{}", buf.len());
        check_pops(&mut buf, &snaps);
    }

    #[test]
    fn oversized_snapshot_empties_the_buffer() {
        let mut buf = RewindBuffer::new(100);
        buf.push(vec![1; 50]);
        buf.push(vec![1; 101]);
        assert_eq!((buf.len(), buf.memory()), (0, 0));
        buf.push(vec![2; 100]);
        assert_eq!(buf.pop(), Some(vec![2; 100]));
    }

    #[test]
    fn identical_snapshots_cost_almost_nothing() {
        let mut buf = RewindBuffer::new(1 << 20);
        for _ in 0..100 { buf.push(vec![0xA5; 200_000]); }
        assert_eq!(buf.len(), 100);
        assert!(buf.memory() < 200_000 + 100 * (ENTRY_OVERHEAD + 8));
    }

    #[test]
    fn stepping_back_stops_at_the_oldest() {
        let mut buf = RewindBuffer::new(1000);
        assert_eq!(buf.step_back(), None);
        buf.push(vec![1]);
        buf.push(vec![2]);
        assert_eq!(buf.step_back(), Some(vec![2]));
        assert_eq!(buf.step_back(), Some(vec![1]));
        assert_eq!(buf.step_back(), Some(vec![1]));
        assert_eq!(buf.len(), 1);
    }

    /// Real game memory: ROM=<path> cargo test --release -- --ignored --nocapture bench
    #[test]
    #[ignore = "benchmark; needs a ROM"]
    fn bench_rewind_on_game_memory() {
        use std::time::Instant;
        let rom = std::fs::read(std::env::var("ROM").expect("set ROM")).unwrap();
        let mut emu = crate::emulator::Emulator::new(&rom, None, Box::new(genesis_audio::NullOut))
            .unwrap();
        // Until save_state exists, use the memories that make up most of it.
        let snapshot = |emu: &crate::emulator::Emulator| {
            let state = emu.save_state();
            if !state.is_empty() { return state }
            let mut s = emu.bus.ram.to_vec();
            s.extend_from_slice(&emu.bus.vdp.vram.0[..]);
            s.extend(emu.bus.vdp.cram.0.iter().flat_map(|w| w.to_le_bytes()));
            s.resize(200_000, 0);
            s
        };
        let mut snaps = Vec::new();
        for frame in 0..3000 {
            emu.run_frame();
            if frame % 3 == 0 { snaps.push(snapshot(&emu)); }
        }
        let t = Instant::now();
        for _ in 0..100 { std::hint::black_box(snapshot(&emu)); }
        println!("snapshot: {} bytes, {:?} each", snaps[0].len(), t.elapsed() / 100);

        let mut buf = RewindBuffer::new(64 << 20);
        let copies = snaps.clone();
        let n = snaps.len() as u32;
        let t = Instant::now();
        for s in copies { buf.push(s); }
        println!("push: {:?} each", t.elapsed() / n);
        assert_eq!(buf.len(), snaps.len());
        let per = (buf.memory() - snaps[0].len()) / (snaps.len() - 1);
        let secs = (64 << 20) / per.max(1) * 3 / 60;
        println!("delta: {per} bytes average; 64 MB holds about {secs} s of play");
        let mut popped = Vec::new();
        let t = Instant::now();
        while let Some(s) = buf.pop() { popped.push(s); }
        println!("pop: {:?} each", t.elapsed() / n);
        popped.reverse();
        assert!(popped == snaps);
    }
}

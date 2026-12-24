//! Serde helpers for save states, for use with `#[serde(with = "...")]`.
//!
//! The emulated machine's structs derive `Serialize`/`Deserialize`, so a new
//! field is part of save states unless it is marked `#[serde(skip)]`. Skip only
//! what belongs to the host; the owner's `restore` must then carry it over.

/// 64-bit hash that detects any change confined to one 8-byte word. Not cryptographic.
pub fn hash64(data: &[u8]) -> u64 {
    let mix = |h: u64, w: u64| (h ^ w).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
    let mut words = data.chunks_exact(8);
    let mut h = data.len() as u64;
    for w in &mut words {
        h = mix(h, u64::from_le_bytes(w.try_into().unwrap()));
    }
    let mut tail = [0u8; 8];
    tail[..words.remainder().len()].copy_from_slice(words.remainder());
    mix(h, u64::from_le_bytes(tail))
}

/// Byte buffers (`Vec<u8>`, `Box<[u8; N]>`), copied in one go.
pub mod bytes {
    use serde::{de, Deserializer, Serializer};
    use std::{fmt, marker::PhantomData};

    pub fn serialize<S: Serializer, B: AsBytes>(buf: &B, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(buf.as_bytes())
    }

    pub fn deserialize<'de, D: Deserializer<'de>, B: AsBytes>(d: D) -> Result<B, D::Error> {
        struct Visitor<B>(PhantomData<B>);
        impl<B: AsBytes> de::Visitor<'_> for Visitor<B> {
            type Value = B;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a byte buffer of the right length")
            }
            fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<B, E> {
                B::from_bytes(v).ok_or_else(|| E::invalid_length(v.len(), &self))
            }
        }
        d.deserialize_bytes(Visitor(PhantomData))
    }

    pub trait AsBytes: Sized {
        fn as_bytes(&self) -> &[u8];
        fn from_bytes(bytes: &[u8]) -> Option<Self>;
    }

    impl AsBytes for Vec<u8> {
        fn as_bytes(&self) -> &[u8] { self }
        fn from_bytes(bytes: &[u8]) -> Option<Self> { Some(bytes.to_vec()) }
    }

    impl<const N: usize> AsBytes for Box<[u8; N]> {
        fn as_bytes(&self) -> &[u8] { &self[..] }
        fn from_bytes(bytes: &[u8]) -> Option<Self> {
            Box::<[u8]>::from(bytes).try_into().ok()
        }
    }
}

/// Arrays longer than the 32 elements serde supports itself.
pub mod array {
    use serde::{de, ser::SerializeTuple, Deserialize, Deserializer, Serialize, Serializer};
    use std::{fmt, marker::PhantomData};

    pub fn serialize<S: Serializer, T: Serialize, const N: usize>(
        array: &[T; N], s: S,
    ) -> Result<S::Ok, S::Error> {
        let mut tuple = s.serialize_tuple(N)?;
        for item in array { tuple.serialize_element(item)?; }
        tuple.end()
    }

    pub fn deserialize<'de, D, T, const N: usize>(d: D) -> Result<[T; N], D::Error>
    where D: Deserializer<'de>, T: Deserialize<'de> + Copy + Default {
        struct Visitor<T, const N: usize>(PhantomData<T>);
        impl<'de, T, const N: usize> de::Visitor<'de> for Visitor<T, N>
        where T: Deserialize<'de> + Copy + Default {
            type Value = [T; N];
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                write!(f, "an array of {N} elements")
            }
            fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<[T; N], A::Error> {
                let mut out = [T::default(); N];
                for (i, slot) in out.iter_mut().enumerate() {
                    *slot = seq.next_element()?.ok_or_else(|| de::Error::invalid_length(i, &self))?;
                }
                Ok(out)
            }
        }
        d.deserialize_tuple(N, Visitor(PhantomData))
    }
}

#[cfg(test)]
mod tests {
    use super::hash64;

    #[test]
    fn hash_detects_every_single_byte_change_and_length() {
        let data: Vec<u8> = (0..61).collect();
        let h = hash64(&data);
        for i in 0..data.len() {
            let mut d = data.clone();
            d[i] ^= 0x10;
            assert_ne!(hash64(&d), h, "byte {i}");
        }
        assert_ne!(hash64(&[0; 3]), hash64(&[0; 4]));
    }
}

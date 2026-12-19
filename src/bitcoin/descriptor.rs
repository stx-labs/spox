//! `raw(<hex>)` BIP-380 descriptors for watched deposit scripts, with the
//! checksum computed here and checked against every checksum Core lists.

use bitcoin::Script;
use bitcoin::ScriptBuf;

/// BIP-380 input characters by symbol, from Core's `src/script/descriptor.cpp`
/// (v25.2 to v32.1).
const INPUT_CHARSET: &[u8; 95] = b"0123456789()[],'/*abcdefgh@:$%{}\
IJKLMNOPQRSTUVWXYZ&+-.;<=>?!^_|~\
ijklmnopqrstuvwxyzABCDEFGH`#\"\\ ";

/// BIP-380 checksum characters, as bech32.
const CHECKSUM_CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

/// BIP-380 BCH generator, one constant per top bit.
const GENERATOR: [u64; 5] = [
    0xf5_dee5_1989,
    0xa9_fdca_3312,
    0x1b_ab10_e32d,
    0x37_06b1_677a,
    0x64_4d62_6ffd,
];

/// Length of a BIP-380 checksum.
pub const CHECKSUM_LEN_CHARS: usize = 8;

/// Length of a P2TR scriptPubKey.
pub const P2TR_SCRIPT_LEN_BYTES: usize = 34;

/// Length of `raw(<P2TR hex>)`.
pub const RAW_P2TR_BODY_LEN_CHARS: usize = "raw(".len() + 2 * P2TR_SCRIPT_LEN_BYTES + ")".len();

/// Length of `raw(<P2TR hex>)#<checksum>`.
pub const RAW_P2TR_DESCRIPTOR_LEN_CHARS: usize = RAW_P2TR_BODY_LEN_CHARS + 1 + CHECKSUM_LEN_CHARS;

/// A byte outside [`INPUT_CHARSET`].
const NOT_IN_CHARSET: u8 = u8::MAX;

/// Symbol of each ASCII byte, or [`NOT_IN_CHARSET`].
const SYMBOL_OF_BYTE: [u8; 128] = symbol_table();

const _: () = assert!(RAW_P2TR_BODY_LEN_CHARS == 73);
const _: () = assert!(RAW_P2TR_DESCRIPTOR_LEN_CHARS == 82);
const _: () = assert!(CHECKSUM_CHARSET.len() == 1 << 5);
const _: () = assert!(INPUT_CHARSET.len() < 3 * 32);
const _: () = assert!(symbols_in_table() == INPUT_CHARSET.len());

/// Fails to compile on a non-ASCII or repeated charset byte.
const fn symbol_table() -> [u8; 128] {
    let mut table = [NOT_IN_CHARSET; 128];
    let mut index = 0;
    while index < INPUT_CHARSET.len() {
        let byte = INPUT_CHARSET[index] as usize;
        assert!(byte < 128);
        assert!(table[byte] == NOT_IN_CHARSET);
        table[byte] = index as u8;
        index += 1;
    }
    table
}

/// Entries that map back to their own charset index.
const fn symbols_in_table() -> usize {
    let mut count = 0;
    let mut byte = 0;
    while byte < SYMBOL_OF_BYTE.len() {
        let symbol = SYMBOL_OF_BYTE[byte];
        if symbol != NOT_IN_CHARSET {
            assert!(INPUT_CHARSET[symbol as usize] as usize == byte);
            count += 1;
        }
        byte += 1;
    }
    count
}

/// Why a descriptor was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DescriptorError {
    /// No `#`.
    #[error("descriptor has no checksum")]
    MissingChecksum,
    /// More than one `#`.
    #[error("descriptor has more than one '#'")]
    MultipleHashes,
    /// A checksum not 8 characters long.
    #[error("checksum has {0} characters, expected 8")]
    ChecksumLength(usize),
    /// A body byte outside the input set.
    #[error("byte {byte:#04x} at {position} is not a BIP-380 input character")]
    InvalidCharacter {
        /// Byte index in the body.
        position: usize,
        /// The byte.
        byte: u8,
    },
    /// The listed checksum differs from the computed one.
    #[error("checksum mismatch: listed {listed}, computed {computed}")]
    ChecksumMismatch {
        /// As listed.
        listed: String,
        /// As computed.
        computed: String,
    },
    /// A `raw(...)` body that is not hex.
    #[error("raw descriptor body is not hex")]
    InvalidHex,
}

/// A checked `listdescriptors` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListedDescriptor {
    /// `raw(<hex>)` and its script.
    Raw(ScriptBuf),
    /// Any other type, never imported by spox.
    Other,
}

/// One BCH polymod step over GF(32).
fn polymod_step(chk: u64, value: u8) -> u64 {
    assert!(value < 32, "polymod input is a 5-bit symbol");
    let top = chk >> 35;
    let mut next = ((chk & 0x7_ffff_ffff) << 5) ^ u64::from(value);
    for (bit, generator) in GENERATOR.iter().enumerate() {
        if (top >> bit) & 1 == 1 {
            next ^= generator;
        }
    }
    next
}

/// The BIP-380 checksum of a descriptor body (before `#`).
pub fn checksum(body: &str) -> Result<[u8; CHECKSUM_LEN_CHARS], DescriptorError> {
    let mut chk: u64 = 1;
    let mut class_count: u8 = 0;
    let mut class_acc: u8 = 0;

    for (position, byte) in body.bytes().enumerate() {
        let symbol = SYMBOL_OF_BYTE
            .get(usize::from(byte))
            .copied()
            .unwrap_or(NOT_IN_CHARSET);
        if symbol == NOT_IN_CHARSET {
            return Err(DescriptorError::InvalidCharacter { position, byte });
        }
        chk = polymod_step(chk, symbol & 31);
        class_acc = class_acc * 3 + (symbol >> 5);
        class_count += 1;
        if class_count == 3 {
            chk = polymod_step(chk, class_acc);
            class_count = 0;
            class_acc = 0;
        }
    }
    if class_count > 0 {
        chk = polymod_step(chk, class_acc);
    }
    for _ in 0..CHECKSUM_LEN_CHARS {
        chk = polymod_step(chk, 0);
    }
    chk ^= 1;

    let mut out = [0u8; CHECKSUM_LEN_CHARS];
    for (index, slot) in out.iter_mut().enumerate() {
        let shift = 5 * (CHECKSUM_LEN_CHARS - 1 - index);
        *slot = CHECKSUM_CHARSET[((chk >> shift) & 31) as usize];
    }
    Ok(out)
}

fn checksum_string(body: &str) -> Result<String, DescriptorError> {
    let sum = checksum(body)?;
    let sum = String::from_utf8(sum.to_vec()).expect("checksum characters are ASCII");
    assert_eq!(sum.len(), CHECKSUM_LEN_CHARS);
    Ok(sum)
}

/// `raw(<hex>)#<checksum>` for a P2TR script. Panics on any other script.
pub fn raw_p2tr_descriptor(script: &Script) -> String {
    assert!(script.is_p2tr(), "monitored deposit scripts are P2TR");
    assert_eq!(script.len(), P2TR_SCRIPT_LEN_BYTES);

    let body = format!("raw({})", script.to_hex_string());
    assert_eq!(body.len(), RAW_P2TR_BODY_LEN_CHARS);
    let sum = checksum_string(&body).expect("raw hex bodies use only BIP-380 input characters");

    let descriptor = format!("{body}#{sum}");
    assert_eq!(descriptor.len(), RAW_P2TR_DESCRIPTOR_LEN_CHARS);
    descriptor
}

/// `raw(<hex>)` for `script`, as `getdescriptorinfo` takes it.
pub fn raw_body(script: &Script) -> String {
    format!("raw({})", script.to_hex_string())
}

/// Check and classify a `listdescriptors` entry. A checksum mismatch is an
/// error whatever the type.
pub fn parse_listed(descriptor: &str) -> Result<ListedDescriptor, DescriptorError> {
    let Some((body, listed)) = descriptor.split_once('#') else {
        return Err(DescriptorError::MissingChecksum);
    };
    if listed.contains('#') {
        return Err(DescriptorError::MultipleHashes);
    }
    if listed.len() != CHECKSUM_LEN_CHARS {
        return Err(DescriptorError::ChecksumLength(listed.len()));
    }
    let computed = checksum_string(body)?;
    if computed != listed {
        return Err(DescriptorError::ChecksumMismatch {
            listed: listed.to_owned(),
            computed,
        });
    }

    let Some(hex) = body
        .strip_prefix("raw(")
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return Ok(ListedDescriptor::Other);
    };
    let script = ScriptBuf::from_hex(hex).map_err(|_| DescriptorError::InvalidHex)?;
    assert_eq!(script.len() * 2, hex.len());
    Ok(ListedDescriptor::Raw(script))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Fixture {
        core_versions: Vec<String>,
        vectors: Vec<Vector>,
    }

    #[derive(serde::Deserialize)]
    struct Vector {
        body: String,
        checksum: String,
    }

    /// Checksum, builder and parser agree with Core on every golden vector,
    /// across all length classes mod 3 and at least two Core versions.
    #[test]
    fn descriptors_match_bitcoin_core_on_every_golden_vector() {
        let text = include_str!("testdata/descriptor_checksums.json");
        let fixture: Fixture = serde_json::from_str(text).expect("fixture parses");
        assert!(fixture.core_versions.len() >= 2);
        let mut classes = [0usize; 3];
        let mut p2tr = 0;
        for vector in &fixture.vectors {
            let local = checksum_string(&vector.body).unwrap();
            assert_eq!(local, vector.checksum, "body {}", vector.body);
            classes[vector.body.len() % 3] += 1;

            let hex = vector
                .body
                .strip_prefix("raw(")
                .unwrap()
                .strip_suffix(')')
                .unwrap();
            let script = ScriptBuf::from_hex(hex).unwrap();
            if script.is_p2tr() {
                p2tr += 1;
                let built = raw_p2tr_descriptor(&script);
                assert_eq!(built, format!("{}#{}", vector.body, vector.checksum));
                assert_eq!(parse_listed(&built), Ok(ListedDescriptor::Raw(script)));
            }
        }
        assert!(classes.iter().all(|count| *count > 0), "{classes:?}");
        assert!(p2tr >= 1_000, "{p2tr}");
    }
}

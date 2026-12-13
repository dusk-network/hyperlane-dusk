// SPDX-License-Identifier: MIT OR Apache-2.0

//! Warp transfer bodies (`types::token_message`) against `TokenMessage.sol`
//! (`abi.encodePacked(bytes32 recipient, uint256 amount, bytes metadata)`),
//! with the amount read as the full uint256, the hook metadata gas limit
//! (`types::metadata`), and the payload of a contract's transfer
//! (`types::contract_transfer`).

#![no_main]

use hyperlane_dusk_fuzz::Reader;
use hyperlane_dusk_types::metadata::{gas_limit, DEFAULT_GAS_USAGE};
use hyperlane_dusk_types::token_message::{decode, encode, encode_with_metadata};
use hyperlane_dusk_types::{decode_contract_transfer, encode_contract_transfer};
use libfuzzer_sys::fuzz_target;

/// The uint256 amount of a TokenMessage as a u64, if it fits; computed
/// without the crate's byte offsets.
fn reference_amount(amount: &[u8]) -> Option<u64> {
    assert_eq!(amount.len(), 32);
    // Big-endian uint256: fits a u64 exactly when its value is below 2^64.
    let mut value: u128 = 0;
    for (position, byte) in amount.iter().enumerate() {
        if position < 16 {
            if *byte != 0 {
                return None;
            }
            continue;
        }
        value = (value << 8) | u128::from(*byte);
    }
    u64::try_from(value).ok()
}

/// The destination, recipient and amount of a contract transfer payload,
/// if `data` is one: the tag and 44 bytes of fields, read without the
/// crate's offsets.
fn reference_contract_transfer(data: &[u8]) -> Option<(u32, [u8; 32], u64)> {
    let fields = data.strip_prefix(b"HLWR")?;
    if fields.len() != 4 + 32 + 8 {
        return None;
    }
    let (destination, fields) = fields.split_at(4);
    let (recipient, amount) = fields.split_at(32);
    Some((
        destination.iter().fold(0, |value, byte| (value << 8) | u32::from(*byte)),
        recipient.try_into().unwrap(),
        amount.iter().fold(0, |value, byte| (value << 8) | u64::from(*byte)),
    ))
}

fuzz_target!(|data: &[u8]| {
    // Arbitrary bodies, as `handle` receives them.
    match decode(data) {
        Some(message) => {
            assert!(data.len() >= 64);
            assert_eq!(message.recipient.as_slice(), &data[..32]);
            assert_eq!(Some(message.amount), reference_amount(&data[32..64]));
            assert_eq!(message.metadata, &data[64..]);
            // Nothing is lost: the fields encode back to the input.
            assert_eq!(
                encode_with_metadata(message.recipient, message.amount, message.metadata),
                data
            );
        }
        None => assert!(data.len() < 64 || reference_amount(&data[32..64]).is_none()),
    }

    // Arbitrary fields, as `transfer_remote` encodes them.
    let mut reader = Reader::new(data);
    let recipient: [u8; 32] = reader.array();
    let amount = match reader.u8() % 6 {
        0 => 0,
        1 => 1,
        2 => u64::MAX,
        3 => u64::MAX - 1,
        4 => 1 << 63,
        _ => reader.u64(),
    };
    // The bits set below in each high byte of the uint256: never none.
    let high_bits = reader.u8().max(1);
    let metadata = reader.rest();
    let plain = encode(recipient, amount);
    assert_eq!(plain.len(), 64);
    assert_eq!(&plain[..32], &recipient);
    assert_eq!(&plain[32..56], &[0u8; 24]);
    assert_eq!(&plain[56..64], &amount.to_be_bytes());
    let with = encode_with_metadata(recipient, amount, metadata);
    assert_eq!(&with[..64], plain.as_slice());
    assert_eq!(&with[64..], metadata);
    let decoded = decode(&with).expect("an encoded body decodes");
    assert_eq!(decoded.recipient, recipient);
    assert_eq!(decoded.amount, amount);
    assert_eq!(decoded.metadata, metadata);

    // Amounts of 2^64 and above are refused rather than truncated, with a
    // bit set in any of the uint256's 24 high bytes, from 2^64 (byte 23) up.
    for byte in 0..24 {
        let mut too_big = plain.clone();
        too_big[32 + byte] |= high_bits;
        assert!(decode(&too_big).is_none(), "high byte {byte} set to {high_bits:#04x}");
    }

    // Arbitrary payloads, as `transfer_remote_from_contract` receives them:
    // only the tag and 44 bytes of fields decode, and nothing is lost.
    let reference = reference_contract_transfer(data);
    assert_eq!(
        decode_contract_transfer(data).map(|t| (t.destination, t.recipient, t.amount)),
        reference
    );
    if let Some((destination, recipient, amount)) = reference {
        assert_eq!(
            encode_contract_transfer(destination, recipient, amount).as_slice(),
            data
        );
    }

    // Arbitrary fields, as a contract encodes them. A byte less, a byte
    // more or another tag is refused.
    let destination = metadata
        .get(..4)
        .map_or(0, |bytes| u32::from_le_bytes(bytes.try_into().unwrap()));
    let payload = encode_contract_transfer(destination, recipient, amount);
    assert_eq!(
        reference_contract_transfer(&payload),
        Some((destination, recipient, amount))
    );
    assert!(decode_contract_transfer(&payload[..payload.len() - 1]).is_none());
    let mut longer = payload.to_vec();
    longer.push(high_bits);
    assert!(decode_contract_transfer(&longer).is_none());
    for byte in 0..4 {
        let mut other_tag = payload;
        other_tag[byte] ^= high_bits;
        assert!(decode_contract_transfer(&other_tag).is_none());
    }

    // Hook metadata: the first 8 bytes, little endian, or the default.
    let expected = if data.len() >= 8 {
        u64::from_le_bytes(data[..8].try_into().unwrap())
    } else {
        DEFAULT_GAS_USAGE
    };
    assert_eq!(gas_limit(data), expected);
});

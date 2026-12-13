// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Payload of a contract-initiated warp transfer.

//! The payload a contract sends to a warp route's
//! `transfer_remote_from_contract`.
//!
//! A contract can't call `transfer_remote` when a dispatch fee is due: the
//! fee is taken from the transaction's deposit, which only the transaction's
//! own target can claim. It sends the DUSK through the transfer contract
//! instead (`contract_to_contract`), which calls the route with a
//! `ReceiveFromContract` whose `data` is this payload.
//!
//! Layout, 48 bytes exactly:
//! ```text
//! [0..4]    tag, ASCII "HLWR"
//! [4..8]    destination domain (u32, big-endian)
//! [8..40]   recipient (H256)
//! [40..48]  amount (u64, big-endian)
//! ```
//!
//! The tag and the exact length keep a payload meant for another callback
//! from being read as a transfer: on the synthetic route the call burns the
//! sending contract's tokens with no allowance.

use crate::H256;

/// The first four bytes of every contract transfer payload.
pub const CONTRACT_TRANSFER_TAG: [u8; 4] = *b"HLWR";

/// The length of a contract transfer payload.
pub const CONTRACT_TRANSFER_LEN: usize = 48;

/// A decoded contract transfer payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContractTransfer {
    /// The destination domain.
    pub destination: u32,
    /// The recipient on the destination chain.
    pub recipient: H256,
    /// The amount to bridge.
    pub amount: u64,
}

/// Encode a contract transfer payload.
#[must_use]
pub fn encode_contract_transfer(
    destination: u32,
    recipient: H256,
    amount: u64,
) -> [u8; CONTRACT_TRANSFER_LEN] {
    let mut data = [0u8; CONTRACT_TRANSFER_LEN];
    data[..4].copy_from_slice(&CONTRACT_TRANSFER_TAG);
    data[4..8].copy_from_slice(&destination.to_be_bytes());
    data[8..40].copy_from_slice(&recipient);
    data[40..].copy_from_slice(&amount.to_be_bytes());
    data
}

/// Decode a contract transfer payload.
///
/// Returns `None` unless `data` is exactly [`CONTRACT_TRANSFER_LEN`] bytes
/// and starts with [`CONTRACT_TRANSFER_TAG`].
#[must_use]
pub fn decode_contract_transfer(data: &[u8]) -> Option<ContractTransfer> {
    let data: &[u8; CONTRACT_TRANSFER_LEN] = data.try_into().ok()?;
    if data[..4] != CONTRACT_TRANSFER_TAG {
        return None;
    }
    Some(ContractTransfer {
        destination: u32::from_be_bytes(data[4..8].try_into().ok()?),
        recipient: data[8..40].try_into().ok()?,
        amount: u64::from_be_bytes(data[40..].try_into().ok()?),
    })
}

/// Authenticate a `transfer_remote_from_contract` callback and decode its
/// payload.
///
/// The call must be the transfer contract's callback of a
/// `contract_to_contract` transfer, which declares the contract that sent
/// the DUSK as `transfer.contract`; a transaction's own call can't forge
/// one (see [`authentic_transfer_callback`]). The source can't be the
/// transfer contract, the route itself or `mailbox`: none of them sends a
/// transfer, so one that names them isn't what it claims to be.
///
/// # Panics
///
/// Panics if the call isn't such a callback, if the source is one of those
/// contracts, or if `transfer.data` isn't a contract transfer payload.
///
/// [`authentic_transfer_callback`]: crate::caller::authentic_transfer_callback
#[cfg(feature = "abi")]
#[must_use]
pub fn authenticated_contract_transfer(
    transfer: &dusk_core::transfer::ReceiveFromContract,
    mailbox: dusk_core::abi::ContractId,
) -> ContractTransfer {
    use dusk_core::abi;
    use dusk_core::transfer::TRANSFER_CONTRACT;

    assert!(
        crate::caller::authentic_transfer_callback(transfer.contract, transfer.contract),
        "Hyperlane: unauthenticated contract transfer"
    );
    assert!(
        transfer.contract != TRANSFER_CONTRACT
            && transfer.contract != abi::self_id()
            && transfer.contract != mailbox,
        "Hyperlane: invalid contract transfer source"
    );
    decode_contract_transfer(&transfer.data).expect("Hyperlane: invalid contract transfer data")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout() {
        let data = encode_contract_transfer(0x0102_0304, [0xAB; 32], 0x1112_1314_1516_1718);
        assert_eq!(&data[..4], b"HLWR");
        assert_eq!(&data[4..8], &[1, 2, 3, 4]);
        assert_eq!(&data[8..40], &[0xAB; 32]);
        assert_eq!(
            &data[40..],
            &[0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18]
        );
    }

    #[test]
    fn roundtrip() {
        for (destination, recipient, amount) in [
            (0, [0u8; 32], 0),
            (1, [0xCD; 32], 1),
            (u32::MAX, [0xFF; 32], u64::MAX),
        ] {
            assert_eq!(
                decode_contract_transfer(&encode_contract_transfer(destination, recipient, amount)),
                Some(ContractTransfer {
                    destination,
                    recipient,
                    amount,
                })
            );
        }
    }

    #[test]
    fn rejects_every_other_length() {
        let data = encode_contract_transfer(7, [0xAB; 32], 9);
        assert!(decode_contract_transfer(&[]).is_none());
        assert!(decode_contract_transfer(&data[..CONTRACT_TRANSFER_LEN - 1]).is_none());
        let mut trailing = data.to_vec();
        trailing.push(0);
        assert!(decode_contract_transfer(&trailing).is_none());
    }

    #[test]
    fn rejects_every_other_tag() {
        for byte in 0..4 {
            for bit in 0..8 {
                let mut data = encode_contract_transfer(7, [0xAB; 32], 9);
                data[byte] ^= 1 << bit;
                assert!(decode_contract_transfer(&data).is_none());
            }
        }
        // A token message body starts with the recipient, not the tag.
        let mut body = [0u8; CONTRACT_TRANSFER_LEN];
        body[..32].copy_from_slice(&[0xAB; 32]);
        assert!(decode_contract_transfer(&body).is_none());
    }
}

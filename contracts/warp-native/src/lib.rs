// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Hyperlane WarpNative contract for Dusk.

//! A warp route for bridging native DUSK tokens via Hyperlane.
//!
//! When sending DUSK to a remote chain, the caller deposits DUSK into this
//! contract via the Moonlight TX `deposit` field. When receiving DUSK from
//! a remote chain, the contract sends DUSK to the recipient via the
//! `contract_to_account` transfer contract call. DUSK for an account the
//! route hasn't paid before waits in escrow until it is claimed, which also
//! registers the account for later transfers.
//!
//! Equivalent to `HypNative` in the Solidity Hyperlane contracts.

#![no_std]
#![cfg(target_family = "wasm")]
#![deny(unused_extern_crates)]
#![deny(missing_docs)]
#![deny(clippy::pedantic)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::needless_pass_by_value)]
#![allow(clippy::used_underscore_binding)]
#![allow(clippy::cast_possible_truncation)]

/// Hyperlane WarpNative contract.
#[dusk_forge::contract(events = [
    events::AccountRegistered,
    events::HookSet,
    events::Initialized,
    events::IsmSet,
    events::OwnershipTransferred,
    events::PendingTransferClaimed,
    events::ReceivedTransferRemote,
    events::RemoteRouterEnrolled,
    events::SentTransferRemote,
])]
mod warp_native {
    extern crate alloc;

    use alloc::collections::BTreeMap;
    use alloc::string::String;
    use alloc::vec::Vec;

    use dusk_bytes::Serializable;
    use dusk_core::abi::{self, ContractId, CONTRACT_ID_BYTES};
    use dusk_core::signatures::bls::PublicKey as AccountPublicKey;
    use dusk_core::transfer::{
        ContractToAccount, ContractToContract, ReceiveFromContract, TRANSFER_CONTRACT,
    };

    use hyperlane_dusk_types::caller;
    use hyperlane_dusk_types::contract_transfer;
    use hyperlane_dusk_types::events;
    use hyperlane_dusk_types::message;
    use hyperlane_dusk_types::token_message;
    use hyperlane_dusk_types::{MessageId, RouteType, H256};

    /// Zero contract ID used as "no contract set".
    const ZERO_CONTRACT: ContractId = ContractId::from_bytes([0u8; CONTRACT_ID_BYTES]);

    /// An outbound transfer, validated and quoted (see
    /// [`WarpNative::quote_outbound`]).
    struct Outbound {
        destination: u32,
        router: H256,
        recipient: H256,
        amount: u64,
        body: Vec<u8>,
        /// What the Mailbox charges for the dispatch.
        fee: u64,
        /// The route's Mailbox credit when the transfer was quoted.
        credit_before: u64,
    }

    // =====================================================================
    // State
    // =====================================================================

    /// WarpNative contract state.
    pub struct WarpNative {
        /// Mailbox contract ID.
        mailbox: ContractId,
        /// Post-dispatch hook override (zero = use Mailbox default).
        hook: ContractId,
        /// ISM override (zero = use Mailbox default).
        ism: ContractId,
        /// Owner identity (Moonlight account hash or contract ID).
        owner: Option<H256>,
        /// Enrolled remote routers per domain.
        enrolled_routers: BTreeMap<u32, H256>,
        /// Registry of external accounts: keccak256(pk) → pk.
        ///
        /// External Dusk accounts use 96-byte BLS public keys that don't
        /// fit in a 32-byte H256. An account is registered when its escrow
        /// is claimed with `claim_pending` or `claim_pending_for`, so that
        /// later inbound transfers can look up the full key. Nothing else
        /// registers one, so every entry stands for a transfer someone sent
        /// it. Every stored key is canonical (see [`canonical_account`]).
        registered_accounts: BTreeMap<H256, AccountPublicKey>,
        /// Pending transfers for recipients who haven't registered yet.
        /// `claim_pending` (the recipient) or `claim_pending_for` (anyone)
        /// pays them out and registers the recipient.
        pending_transfers: BTreeMap<H256, u64>,
        /// Aggregate DUSK liability reserved for pending recipients.
        pending_total: u64,
    }

    impl WarpNative {
        /// Creates a new empty state.
        pub const fn new() -> Self {
            Self {
                mailbox: ZERO_CONTRACT,
                hook: ZERO_CONTRACT,
                ism: ZERO_CONTRACT,
                owner: None,
                enrolled_routers: BTreeMap::new(),
                registered_accounts: BTreeMap::new(),
                pending_transfers: BTreeMap::new(),
                pending_total: 0,
            }
        }

        // =================================================================
        // Initialization
        // =================================================================

        /// Initialize the native DUSK warp route.
        pub fn init(
            &mut self,
            mailbox: ContractId,
            owner: H256,
            enrolled_routers: Vec<(u32, H256)>,
        ) {
            assert!(self.owner.is_none(), "WarpNative: already initialized");
            assert!(owner != [0u8; 32], "WarpNative: owner cannot be zero");
            assert!(
                mailbox != ZERO_CONTRACT,
                "WarpNative: mailbox cannot be zero"
            );
            self.mailbox = mailbox;
            self.owner = Some(owner);
            for (domain, router) in enrolled_routers {
                assert!(router != [0u8; 32], "WarpNative: router cannot be zero");
                self.enrolled_routers.insert(domain, router);
                abi::emit(
                    events::RemoteRouterEnrolled::TOPIC,
                    events::RemoteRouterEnrolled { domain, router },
                );
            }
            abi::emit(
                events::Initialized::TOPIC,
                events::Initialized {
                    contract_type: events::CONTRACT_WARP_NATIVE,
                    owner,
                    mailbox: mailbox.to_bytes(),
                    local_domain: 0,
                },
            );
        }

        // =================================================================
        // Account registration
        // =================================================================

        /// Check whether an H256 has a registered account.
        pub fn is_registered(&self, h: H256) -> bool {
            self.registered_accounts.contains_key(&h)
        }

        /// Register the transaction's sender and pay it the DUSK escrowed for
        /// its hash.
        ///
        /// The sender is `abi::public_sender()`, which the node decodes from
        /// the transaction's compressed encoding, so it is already
        /// canonical. Registering it means later transfers to it are paid
        /// out directly, as after [`Self::claim_pending_for`]. A call with
        /// nothing in escrow reverts and registers nothing.
        pub fn claim_pending(&mut self) {
            let pk = abi::public_sender().expect("WarpNative: claim_pending requires Moonlight TX");
            let h = self.register(pk);
            self.claim_pending_to(h, pk);
        }

        /// Register `account` and pay it the DUSK escrowed for
        /// `keccak256(account)`.
        ///
        /// Anyone can call this and pay its gas, so a recipient whose only
        /// DUSK is in escrow can still receive it. `account` is decoded to
        /// its canonical form first, and the escrow lookup, the registration
        /// and the payment all use that key: the one its owner signs with,
        /// whatever limbs the caller sends. A key that doesn't decode to a
        /// valid public key reverts, and so does a call with nothing in
        /// escrow, so this can't register a key nobody has sent DUSK to.
        pub fn claim_pending_for(&mut self, account: AccountPublicKey) {
            let account = canonical_account(&account);
            let h = self.register(account);
            self.claim_pending_to(h, account);
        }

        /// Pay the DUSK escrowed for `h`, the hash of `pk`, to `pk`.
        fn claim_pending_to(&mut self, h: H256, pk: AccountPublicKey) {
            let amount = self.pending_transfers.remove(&h).unwrap_or(0);
            assert!(amount > 0, "WarpNative: no pending transfers");
            self.pending_total = self
                .pending_total
                .checked_sub(amount)
                .expect("WarpNative: pending liability underflow");

            let transfer = ContractToAccount {
                account: pk,
                value: amount,
            };
            let _: () = abi::call(TRANSFER_CONTRACT, "contract_to_account", &transfer)
                .expect("WarpNative: contract_to_account failed");
            abi::emit(
                events::PendingTransferClaimed::TOPIC,
                events::PendingTransferClaimed {
                    recipient: h,
                    amount,
                },
            );
        }

        /// Claim pending DUSK addressed to the immediate calling contract.
        ///
        /// The recipient contract must expose a `receive_native_pending`
        /// transfer callback and authenticate this route as the declared
        /// transfer source. Root Moonlight callers must use [`Self::claim_pending`].
        pub fn claim_pending_contract(&mut self) {
            let recipient = abi::caller().expect("WarpNative: contract caller unavailable");
            assert!(
                recipient != TRANSFER_CONTRACT,
                "WarpNative: claim_pending_contract requires contract caller"
            );
            let recipient_h256 = recipient.to_bytes();
            let amount = self.pending_transfers.remove(&recipient_h256).unwrap_or(0);
            assert!(amount > 0, "WarpNative: no pending transfers");
            self.pending_total = self
                .pending_total
                .checked_sub(amount)
                .expect("WarpNative: pending liability underflow");

            let transfer = ContractToContract {
                contract: recipient,
                value: amount,
                fn_name: String::from("receive_native_pending"),
                data: Vec::new(),
            };
            let _: () = abi::call(TRANSFER_CONTRACT, "contract_to_contract", &transfer)
                .expect("WarpNative: contract_to_contract failed");
            abi::emit(
                events::PendingTransferClaimed::TOPIC,
                events::PendingTransferClaimed {
                    recipient: recipient_h256,
                    amount,
                },
            );
        }

        /// Returns the pending (escrowed) balance for an H256 recipient.
        pub fn pending_balance(&self, h: H256) -> u64 {
            self.pending_transfers.get(&h).copied().unwrap_or(0)
        }

        /// Returns the aggregate native-DUSK liability held in escrow.
        pub fn pending_total(&self) -> u64 {
            self.pending_total
        }

        /// Deployment compatibility version. Version 6 adds
        /// `transfer_remote_from_contract` and `route_type`. Version 5 drops
        /// `register_account`: only a claim of escrow registers an account.
        /// Version 4: `claim_pending_for` pays the decoded key, and
        /// `claim_pending` registers the sender. Version 3 added
        /// `claim_pending_for`.
        #[allow(clippy::unused_self)] // Contract queries are instance methods in the Dusk ABI.
        pub fn state_version(&self) -> u32 {
            6
        }

        /// Warp route type ([`RouteType::Native`]).
        #[allow(clippy::unused_self)] // Contract queries are instance methods in the Dusk ABI.
        pub fn route_type(&self) -> u8 {
            RouteType::Native as u8
        }

        // =================================================================
        // Warp Route: transfer_remote (send — lock DUSK)
        // =================================================================

        /// Send native DUSK to a remote chain.
        ///
        /// The caller must include a Moonlight TX deposit equal to the bridged
        /// `amount` plus the quoted dispatch fee. Only a transaction's own
        /// call can claim a deposit: a contract uses
        /// [`Self::transfer_remote_from_contract`].
        pub fn transfer_remote(
            &mut self,
            destination: u32,
            recipient: H256,
            amount: u64,
        ) -> MessageId {
            let outbound = self.quote_outbound(destination, recipient, amount);
            let deposit = amount
                .checked_add(outbound.fee)
                .expect("WarpNative: transfer deposit overflow");

            // Claim the exact bridge amount plus this dispatch's fee. Only
            // the fee is forwarded to the Mailbox.
            let _: () = abi::call(TRANSFER_CONTRACT, "deposit", &deposit)
                .expect("WarpNative: deposit failed — incorrect amount or dispatch fee");
            self.dispatch_outbound(outbound)
        }

        /// Send a contract's native DUSK to a remote chain.
        ///
        /// A contract calls the transfer contract's `contract_to_contract`
        /// with this route as `contract`, this function as `fn_name`, the
        /// payload of [`contract_transfer`] (destination, recipient and
        /// amount) as `data`, and a `value` of exactly the amount plus the
        /// fee [`Self::quote_transfer_remote`] returns. The route keeps the
        /// amount and forwards the fee to the Mailbox. The transfer contract
        /// returns nothing, so the caller reads the Mailbox `nonce` before the
        /// call, checks that it increased by 1 afterwards, and reads
        /// `dispatched_id` at that pre-call nonce.
        ///
        /// Only that callback is accepted, with the calling contract as the
        /// source it declares; a transaction's own call reverts.
        pub fn transfer_remote_from_contract(&mut self, transfer: ReceiveFromContract) {
            let request =
                contract_transfer::authenticated_contract_transfer(&transfer, self.mailbox);
            let outbound =
                self.quote_outbound(request.destination, request.recipient, request.amount);
            let expected = request
                .amount
                .checked_add(outbound.fee)
                .expect("WarpNative: transfer value overflow");
            assert!(
                transfer.value == expected,
                "WarpNative: value must equal the amount plus the dispatch fee"
            );
            self.dispatch_outbound(outbound);
        }

        /// Quote the native-DUSK fee that accompanies `transfer_remote`.
        ///
        /// The Moonlight transaction deposit is `amount + returned_fee`.
        pub fn quote_transfer_remote(&self, destination: u32, recipient: H256, amount: u64) -> u64 {
            let (router, body) = self.outbound_message(destination, recipient, amount);
            self.quote_dispatch(destination, router, body)
        }

        // =================================================================
        // Warp Route: handle (receive — unlock DUSK)
        // =================================================================

        /// Handle an incoming cross-chain message.
        ///
        /// Called by the Mailbox when a message is delivered. Sends DUSK
        /// from this contract's balance to the recipient's registered
        /// account via the transfer contract.
        pub fn handle(&mut self, origin: u32, sender: H256, body: Vec<u8>) {
            // Verify caller is the Mailbox
            let caller = abi::caller().expect("WarpNative: cannot determine caller");
            assert!(
                caller == self.mailbox,
                "WarpNative: caller is not the Mailbox"
            );

            // Verify sender is an enrolled router
            let enrolled = self.enrolled_routers.get(&origin);
            assert!(
                matches!(enrolled, Some(enrolled_sender) if *enrolled_sender == sender),
                "WarpNative: sender is not enrolled router for origin"
            );

            // Decode token message
            let msg = token_message::decode(&body).expect("WarpNative: invalid token message");
            assert!(msg.amount > 0, "WarpNative: amount must be > 0");
            assert!(
                msg.recipient != [0u8; 32],
                "WarpNative: recipient cannot be zero"
            );

            // Pending claims reserve custody. A registered delivery must not
            // consume DUSK already promised to an unregistered recipient, and
            // a new escrow may not finalize an unbacked claim.
            self.assert_unreserved_dusk(msg.amount);

            // Try to send DUSK to the recipient. If they're registered,
            // transfer directly. Otherwise, hold in escrow.
            if let Some(pk) = self.registered_accounts.get(&msg.recipient) {
                let transfer = ContractToAccount {
                    account: *pk,
                    value: msg.amount,
                };
                let _: () = abi::call(TRANSFER_CONTRACT, "contract_to_account", &transfer)
                    .expect("WarpNative: contract_to_account failed");
            } else {
                // Recipient not registered — hold funds in escrow until
                // `claim_pending` or `claim_pending_for` pays them out.
                let pending = self.pending_transfers.entry(msg.recipient).or_insert(0);
                *pending = pending
                    .checked_add(msg.amount)
                    .expect("WarpNative: pending overflow");
                self.pending_total = self
                    .pending_total
                    .checked_add(msg.amount)
                    .expect("WarpNative: total pending overflow");
            }

            abi::emit(
                events::ReceivedTransferRemote::TOPIC,
                events::ReceivedTransferRemote {
                    origin,
                    recipient: msg.recipient,
                    amount: msg.amount,
                },
            );
        }

        /// Returns the ISM override for this contract.
        pub fn interchain_security_module(&self) -> ContractId {
            self.ism
        }

        // =================================================================
        // Queries
        // =================================================================

        /// Returns the Mailbox contract ID.
        pub fn mailbox(&self) -> ContractId {
            self.mailbox
        }

        /// Returns the hook override.
        pub fn hook(&self) -> ContractId {
            self.hook
        }

        /// Returns the owner identity.
        pub fn owner(&self) -> Option<H256> {
            self.owner
        }

        /// Returns the enrolled router for a domain.
        pub fn enrolled_router(&self, domain: u32) -> H256 {
            self.enrolled_routers
                .get(&domain)
                .copied()
                .unwrap_or([0u8; 32])
        }

        // =================================================================
        // Admin
        // =================================================================

        /// Enroll a remote router for a domain. Owner only.
        pub fn enroll_remote_router(&mut self, domain: u32, router: H256) {
            self.only_owner();
            assert!(router != [0u8; 32], "WarpNative: router cannot be zero");
            self.enrolled_routers.insert(domain, router);
            abi::emit(
                events::RemoteRouterEnrolled::TOPIC,
                events::RemoteRouterEnrolled { domain, router },
            );
        }

        /// Set the hook override. Owner only.
        pub fn set_hook(&mut self, hook: ContractId) {
            self.only_owner();
            self.hook = hook;
            abi::emit(
                events::HookSet::TOPIC,
                events::HookSet {
                    hook: hook.to_bytes(),
                },
            );
        }

        /// Set the ISM override. Owner only.
        pub fn set_ism(&mut self, ism: ContractId) {
            self.only_owner();
            self.ism = ism;
            abi::emit(
                events::IsmSet::TOPIC,
                events::IsmSet {
                    ism: ism.to_bytes(),
                },
            );
        }

        /// Withdraw this route's unused Mailbox dispatch-fee credit.
        ///
        /// Owner only. The Mailbox sees this route as the payer and sends the
        /// withdrawn native DUSK to the explicit Moonlight recipient. It
        /// decodes the recipient's key first and pays the account that signs
        /// with it, so a forged twin of the key can't divert the payout; the
        /// decoding costs about 57M gas.
        pub fn withdraw_dispatch_credit(&mut self, recipient: AccountPublicKey, amount: u64) {
            self.only_owner();
            let _: () = abi::call(
                self.mailbox,
                "withdraw_dispatch_credit",
                &(recipient, amount),
            )
            .expect("WarpNative: dispatch credit withdrawal failed");
        }

        /// Transfer ownership. Owner only.
        pub fn transfer_ownership(&mut self, new_owner: H256) {
            self.only_owner();
            assert!(
                new_owner != [0u8; 32],
                "WarpNative: new owner cannot be zero"
            );
            let previous_owner = self.owner.expect("WarpNative: no owner set");
            self.owner = Some(new_owner);
            abi::emit(
                events::OwnershipTransferred::TOPIC,
                events::OwnershipTransferred {
                    previous_owner,
                    new_owner,
                },
            );
        }

        // =================================================================
        // Internal helpers
        // =================================================================

        /// Map `keccak256(pk)` to `pk` and return the hash. `pk` must be
        /// canonical: the transaction's public sender, or a key from
        /// [`canonical_account`].
        fn register(&mut self, pk: AccountPublicKey) -> H256 {
            let h = message::keccak256(&pk.to_bytes());
            self.registered_accounts.insert(h, pk);
            abi::emit(
                events::AccountRegistered::TOPIC,
                events::AccountRegistered { account_hash: h },
            );
            h
        }

        /// Query the route's current Mailbox credit.
        fn dispatch_credit(&self) -> u64 {
            abi::call(self.mailbox, "fee_credit", &(abi::self_id().to_bytes(),))
                .expect("WarpNative: fee credit query failed")
        }

        /// Quote dispatch with this route as the encoded sender.
        fn quote_dispatch(&self, destination: u32, router: H256, body: Vec<u8>) -> u64 {
            abi::call(
                self.mailbox,
                "quote_dispatch_for_contract",
                &(destination, router, body, Vec::<u8>::new(), self.hook),
            )
            .expect("WarpNative: dispatch quote failed")
        }

        /// Check an outbound transfer and return the router it goes to and
        /// its message body.
        fn outbound_message(
            &self,
            destination: u32,
            recipient: H256,
            amount: u64,
        ) -> (H256, Vec<u8>) {
            assert!(amount > 0, "WarpNative: amount must be > 0");
            assert!(
                recipient != [0u8; 32],
                "WarpNative: recipient cannot be zero"
            );
            let router = *self
                .enrolled_routers
                .get(&destination)
                .expect("WarpNative: no router enrolled for destination");
            (router, token_message::encode(recipient, amount))
        }

        /// Check an outbound transfer and quote its dispatch, before any
        /// DUSK moves.
        fn quote_outbound(&self, destination: u32, recipient: H256, amount: u64) -> Outbound {
            let (router, body) = self.outbound_message(destination, recipient, amount);
            let credit_before = self.dispatch_credit();
            let fee = self.quote_dispatch(destination, router, body.clone());
            Outbound {
                destination,
                router,
                recipient,
                amount,
                body,
                fee,
                credit_before,
            }
        }

        /// Dispatch a transfer whose amount and fee this route now holds:
        /// forward the fee to the Mailbox, dispatch, and check that the
        /// dispatch spent exactly that fee.
        fn dispatch_outbound(&self, outbound: Outbound) -> MessageId {
            self.forward_dispatch_fee(outbound.fee);
            let message_id: MessageId = abi::call(
                self.mailbox,
                "dispatch",
                &(
                    outbound.destination,
                    outbound.router,
                    outbound.body,
                    Vec::<u8>::new(),
                    self.hook,
                ),
            )
            .expect("WarpNative: dispatch failed");
            assert_eq!(
                self.dispatch_credit(),
                outbound.credit_before,
                "WarpNative: dispatch must consume only caller-funded credit"
            );

            abi::emit(
                events::SentTransferRemote::TOPIC,
                events::SentTransferRemote {
                    destination: outbound.destination,
                    recipient: outbound.recipient,
                    amount: outbound.amount,
                },
            );
            message_id
        }

        /// Forward the dispatch portion of the DUSK a transfer brought.
        fn forward_dispatch_fee(&self, fee: u64) {
            if fee == 0 {
                return;
            }
            let transfer = ContractToContract {
                contract: self.mailbox,
                value: fee,
                fn_name: String::from("receive_dispatch_funding"),
                data: Vec::new(),
            };
            let _: () = abi::call(TRANSFER_CONTRACT, "contract_to_contract", &transfer)
                .expect("WarpNative: dispatch fee forwarding failed");
        }

        /// Panics if the caller is not the owner.
        fn only_owner(&self) {
            let owner = self.owner.expect("WarpNative: no owner set");
            assert!(
                caller::effective_caller() == owner,
                "WarpNative: caller is not the owner"
            );
        }

        /// Ensure `amount` can be paid without consuming existing escrow.
        fn assert_unreserved_dusk(&self, amount: u64) {
            let balance: u64 = abi::call(TRANSFER_CONTRACT, "contract_balance", &abi::self_id())
                .expect("WarpNative: balance query failed");
            let available = balance
                .checked_sub(self.pending_total)
                .expect("WarpNative: pending liability exceeds custody");
            assert!(
                available >= amount,
                "WarpNative: insufficient unreserved DUSK"
            );
        }
    }

    /// Decode a caller-supplied account key to the key its owner signs with.
    ///
    /// The archive check accepts any limbs in a public key. A recipient hash
    /// covers only the compressed encoding (`to_bytes`): x reduced mod p, the
    /// infinity flag and the sign of y. The transfer contract pays the raw
    /// limbs (`to_raw_bytes`). So a forged key can share a recipient's hash
    /// and still be paid into an account nobody can sign for. Decoding the
    /// compressed bytes gives the one canonical key with that hash.
    ///
    /// # Panics
    ///
    /// Panics if the encoding isn't a valid public key, including the
    /// identity, which nobody can sign for.
    fn canonical_account(account: &AccountPublicKey) -> AccountPublicKey {
        AccountPublicKey::from_bytes(&account.to_bytes())
            .ok()
            // `from_bytes` checks that the point is on the curve and in G2,
            // so `is_valid` would only add the identity check, at the cost
            // of a second subgroup check (about 22M gas). The default key is
            // the identity.
            .filter(|pk| *pk != AccountPublicKey::default())
            .expect("WarpNative: invalid account public key")
    }
}

// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Hyperlane WarpDrc20Collateral contract for Dusk.

//! A collateral warp route that locks/unlocks an existing DRC20 token
//! for cross-chain transfers via Hyperlane.
//!
//! When sending tokens to a remote chain, this contract locks the DRC20
//! tokens (via `transfer_from`). When receiving tokens from a remote chain,
//! it unlocks them (via `transfer`) to the recipient. Tokens for an account
//! the route hasn't paid before wait in escrow until they are claimed, which
//! also registers the account for later transfers.
//!
//! Equivalent to `HypERC20Collateral` in the Solidity Hyperlane contracts.

#![no_std]
#![cfg(target_family = "wasm")]
#![deny(unused_extern_crates)]
#![deny(missing_docs)]
#![deny(clippy::pedantic)]
#![allow(clippy::doc_markdown)]
#![allow(clippy::needless_pass_by_value)]
#![allow(clippy::used_underscore_binding)]
#![allow(clippy::cast_possible_truncation)]

/// Hyperlane WarpDrc20Collateral contract.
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
mod warp_drc20_collateral {
    extern crate alloc;

    use alloc::collections::BTreeMap;
    use alloc::string::String;
    use alloc::vec::Vec;
    use dusk_core::abi::{self, ContractId, CONTRACT_ID_BYTES};
    use dusk_core::signatures::bls::PublicKey as AccountPublicKey;
    use dusk_core::transfer::{ContractToContract, ReceiveFromContract, TRANSFER_CONTRACT};

    use dusk_bytes::Serializable;

    use hyperlane_dusk_types::caller;
    use hyperlane_dusk_types::contract_transfer;
    use hyperlane_dusk_types::drc20::{self, Account, BalanceOf, TransferCall, TransferFromCall};
    use hyperlane_dusk_types::events;
    use hyperlane_dusk_types::message;
    use hyperlane_dusk_types::token_message;
    use hyperlane_dusk_types::{MessageId, RouteType, H256};

    /// Zero contract ID used as "no contract set".
    const ZERO_CONTRACT: ContractId = ContractId::from_bytes([0u8; CONTRACT_ID_BYTES]);

    /// An outbound transfer, validated and quoted (see
    /// [`WarpDrc20Collateral::quote_outbound`]).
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

    /// WarpDrc20Collateral contract state.
    pub struct WarpDrc20Collateral {
        /// The DRC20 token contract to lock/unlock.
        wrapped_token: ContractId,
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
        /// Registry of external accounts: keccak256(pk.to_bytes()) → pk.
        ///
        /// External Dusk accounts use 96-byte BLS public keys that don't
        /// fit in a 32-byte H256. An account is registered when its escrow
        /// is claimed with `claim_pending` or `claim_pending_for`, so that
        /// later inbound transfers can resolve to its External account.
        /// Nothing else registers one, so every entry stands for a transfer
        /// someone sent it. Every stored key is canonical (see
        /// [`canonical_account`]).
        registered_accounts: BTreeMap<H256, AccountPublicKey>,
        /// Pending transfers for recipients who haven't registered yet.
        ///
        /// `claim_pending` (the recipient) or `claim_pending_for` (anyone)
        /// pays out the wrapped DRC20 tokens and registers the recipient.
        pending_transfers: BTreeMap<H256, u64>,
        /// Aggregate pending liability reserved against wrapped-token custody.
        pending_total: u64,
        /// Held while `transfer_remote`, `transfer_remote_from_contract`,
        /// `handle`, a claim or `withdraw_dispatch_credit` runs (see
        /// [`Self::enter`]).
        entered: bool,
    }

    impl WarpDrc20Collateral {
        /// Creates a new empty state.
        pub const fn new() -> Self {
            Self {
                wrapped_token: ZERO_CONTRACT,
                mailbox: ZERO_CONTRACT,
                hook: ZERO_CONTRACT,
                ism: ZERO_CONTRACT,
                owner: None,
                enrolled_routers: BTreeMap::new(),
                registered_accounts: BTreeMap::new(),
                pending_transfers: BTreeMap::new(),
                pending_total: 0,
                entered: false,
            }
        }

        // =================================================================
        // Initialization
        // =================================================================

        /// Initialize the collateral warp route.
        pub fn init(
            &mut self,
            wrapped_token: ContractId,
            mailbox: ContractId,
            owner: H256,
            enrolled_routers: Vec<(u32, H256)>,
        ) {
            assert!(self.owner.is_none(), "WarpCollateral: already initialized");
            assert!(owner != [0u8; 32], "WarpCollateral: owner cannot be zero");
            assert!(
                mailbox != ZERO_CONTRACT,
                "WarpCollateral: mailbox cannot be zero"
            );
            assert!(
                wrapped_token != ZERO_CONTRACT,
                "WarpCollateral: wrapped token cannot be zero"
            );
            self.wrapped_token = wrapped_token;
            self.mailbox = mailbox;
            self.owner = Some(owner);
            for (domain, router) in enrolled_routers {
                assert!(router != [0u8; 32], "WarpCollateral: router cannot be zero");
                self.enrolled_routers.insert(domain, router);
                abi::emit(
                    events::RemoteRouterEnrolled::TOPIC,
                    events::RemoteRouterEnrolled { domain, router },
                );
            }
            abi::emit(
                events::Initialized::TOPIC,
                events::Initialized {
                    contract_type: events::CONTRACT_WARP_DRC20_COLLATERAL,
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

        /// Register the transaction's sender and pay it the wrapped DRC20
        /// tokens escrowed for its hash.
        ///
        /// The sender is `abi::public_sender()`, which the node decodes from
        /// the transaction's compressed encoding, so it is already
        /// canonical. Registering it means later transfers to it are paid
        /// out directly, as after [`Self::claim_pending_for`]. A call with
        /// nothing in escrow reverts and registers nothing.
        pub fn claim_pending(&mut self) {
            self.enter();
            let pk =
                abi::public_sender().expect("WarpCollateral: claim_pending requires Moonlight TX");
            let h = self.register(pk);
            self.claim_pending_to(h, Account::moonlight(&pk));
            self.exit();
        }

        /// Register `account` and pay it the tokens escrowed for
        /// `keccak256(account)`.
        ///
        /// Anyone can call this and pay its gas, so a recipient that holds no
        /// DUSK can still receive. `account` is decoded to its canonical form
        /// first, and the escrow lookup, the registration and the payment all
        /// use that key: the one its owner signs with, whatever limbs the
        /// caller sends. A key that doesn't decode to a valid public key
        /// reverts, and so does a call with nothing in escrow, so this can't
        /// register a key nobody has sent tokens to.
        pub fn claim_pending_for(&mut self, account: AccountPublicKey) {
            self.enter();
            let account = canonical_account(&account);
            let h = self.register(account);
            self.claim_pending_to(h, Account::moonlight(&account));
            self.exit();
        }

        /// Claim pending wrapped DRC20 tokens for the calling contract.
        ///
        /// The pending-recipient key is the immediate caller's `ContractId`
        /// bytes. The Moonlight transfer contract is rejected as a root
        /// caller so it cannot be confused with the intended recipient.
        pub fn claim_pending_contract(&mut self) {
            self.enter();
            let contract = abi::caller().expect("WarpCollateral: contract caller unavailable");
            assert!(
                contract != TRANSFER_CONTRACT,
                "WarpCollateral: claim_pending_contract requires contract caller"
            );
            self.claim_pending_to(contract.to_bytes(), Account::Contract(contract));
            self.exit();
        }

        /// Returns the pending (escrowed) balance for an H256 recipient.
        pub fn pending_balance(&self, h: H256) -> u64 {
            self.pending_transfers.get(&h).copied().unwrap_or(0)
        }

        /// Returns the aggregate wrapped-token liability held in escrow.
        pub fn pending_total(&self) -> u64 {
            self.pending_total
        }

        /// Deployment compatibility version. Version 8 adds
        /// `transfer_remote_from_contract` and `route_type`. Version 7 drops
        /// `register_account`: only a claim of escrow registers an account.
        /// Version 6: `transfer_remote`, `handle`, the claims and
        /// `withdraw_dispatch_credit` can't be re-entered. Version 5:
        /// `claim_pending_for` pays the decoded key, and `claim_pending`
        /// registers the sender. Version 4 added `claim_pending_for`.
        #[allow(clippy::unused_self)]
        pub fn state_version(&self) -> u32 {
            8
        }

        /// Warp route type ([`RouteType::Collateral`]).
        #[allow(clippy::unused_self)] // Contract queries are instance methods in the Dusk ABI.
        pub fn route_type(&self) -> u8 {
            RouteType::Collateral as u8
        }

        // =================================================================
        // Warp Route: transfer_remote (send — lock tokens)
        // =================================================================

        /// Send tokens to a remote chain by locking them in this contract.
        ///
        /// The caller must have approved this contract to spend `amount`
        /// of the wrapped DRC20 token via `approve()`. The dispatch fee is
        /// the transaction's deposit, which only a transaction's own call
        /// can claim: a contract can call this only when the fee is zero,
        /// and otherwise uses [`Self::transfer_remote_from_contract`].
        pub fn transfer_remote(
            &mut self,
            destination: u32,
            recipient: H256,
            amount: u64,
        ) -> MessageId {
            self.enter();
            let outbound = self.quote_outbound(destination, recipient, amount);
            // Claim the caller's exact Moonlight deposit.
            if outbound.fee > 0 {
                let _: () = abi::call(TRANSFER_CONTRACT, "deposit", &outbound.fee)
                    .expect("WarpCollateral: dispatch fee deposit failed");
            }
            let message_id = self.dispatch_outbound(outbound, drc20::sender_account());
            self.exit();
            message_id
        }

        /// Send a contract's tokens to a remote chain, with the dispatch fee
        /// it sends along.
        ///
        /// A contract approves this route for `amount` of the wrapped token,
        /// then calls the transfer contract's `contract_to_contract` with
        /// this route as `contract`, this function as `fn_name`, the payload
        /// of [`contract_transfer`] (destination, recipient and amount) as
        /// `data`, and a `value` of exactly the fee
        /// [`Self::quote_transfer_remote`] returns. The transfer contract
        /// returns nothing, so the caller reads the Mailbox `nonce` before the
        /// call, checks that it increased by 1 afterwards (since the wrapped
        /// token executes before dispatch), and reads `dispatched_id` at that
        /// pre-call nonce. With a fee of zero the transfer contract still
        /// requires an existing balance entry for the caller, so a contract
        /// without one calls [`Self::transfer_remote`] instead.
        ///
        /// Only that callback is accepted, with the calling contract as the
        /// source it declares; a transaction's own call reverts. The tokens
        /// are locked from that contract, out of its allowance to this
        /// route.
        pub fn transfer_remote_from_contract(&mut self, transfer: ReceiveFromContract) {
            self.enter();
            let request =
                contract_transfer::authenticated_contract_transfer(&transfer, self.mailbox);
            let outbound =
                self.quote_outbound(request.destination, request.recipient, request.amount);
            assert!(
                transfer.value == outbound.fee,
                "WarpCollateral: value must equal the dispatch fee"
            );
            // The transfer contract is this frame's caller, so the owner is
            // the contract it names, never `drc20::sender_account()`.
            self.dispatch_outbound(outbound, Account::Contract(transfer.contract));
            self.exit();
        }

        /// Quote the native-DUSK fee that must accompany `transfer_remote`.
        pub fn quote_transfer_remote(&self, destination: u32, recipient: H256, amount: u64) -> u64 {
            let (router, body) = self.outbound_message(destination, recipient, amount);
            self.quote_dispatch(destination, router, body)
        }

        // =================================================================
        // Warp Route: handle (receive — unlock tokens)
        // =================================================================

        /// Handle an incoming cross-chain message.
        ///
        /// Called by the Mailbox when a message is delivered. Unlocks
        /// wrapped DRC20 tokens to the recipient.
        pub fn handle(&mut self, origin: u32, sender: H256, body: Vec<u8>) {
            self.enter();
            // Verify caller is the Mailbox
            let caller = abi::caller().expect("WarpCollateral: cannot determine caller");
            assert!(
                caller == self.mailbox,
                "WarpCollateral: caller is not the Mailbox"
            );

            // Verify sender is an enrolled router
            let enrolled = self.enrolled_routers.get(&origin);
            assert!(
                matches!(enrolled, Some(enrolled_sender) if *enrolled_sender == sender),
                "WarpCollateral: sender is not enrolled router for origin"
            );

            // Decode token message
            let msg = token_message::decode(&body).expect("WarpCollateral: invalid token message");
            assert!(msg.amount > 0, "WarpCollateral: amount must be > 0");
            assert!(
                msg.recipient != [0u8; 32],
                "WarpCollateral: recipient cannot be zero"
            );

            // Pending claims reserve custody. A registered delivery must not
            // consume collateral already promised to an unregistered
            // recipient, and a new escrow may not finalize an unbacked claim.
            self.assert_unreserved_collateral(msg.amount);

            // If the recipient is registered, transfer immediately.
            // Otherwise, hold the wrapped tokens in this contract's DRC20
            // balance until the recipient registers and claims them.
            if let Some(pk) = self.registered_accounts.get(&msg.recipient) {
                self.transfer_collateral_exact(Account::moonlight(pk), msg.amount);
            } else {
                let pending = self.pending_transfers.entry(msg.recipient).or_insert(0);
                *pending = pending
                    .checked_add(msg.amount)
                    .expect("WarpCollateral: pending overflow");
                self.pending_total = self
                    .pending_total
                    .checked_add(msg.amount)
                    .expect("WarpCollateral: total pending overflow");
            }

            abi::emit(
                events::ReceivedTransferRemote::TOPIC,
                events::ReceivedTransferRemote {
                    origin,
                    recipient: msg.recipient,
                    amount: msg.amount,
                },
            );
            self.exit();
        }

        /// Returns the ISM override for this contract.
        pub fn interchain_security_module(&self) -> ContractId {
            self.ism
        }

        // =================================================================
        // Queries
        // =================================================================

        /// Returns the wrapped DRC20 token contract ID.
        pub fn wrapped_token(&self) -> ContractId {
            self.wrapped_token
        }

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
            assert!(router != [0u8; 32], "WarpCollateral: router cannot be zero");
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
            self.enter();
            self.only_owner();
            let _: () = abi::call(
                self.mailbox,
                "withdraw_dispatch_credit",
                &(recipient, amount),
            )
            .expect("WarpCollateral: dispatch credit withdrawal failed");
            self.exit();
        }

        /// Transfer ownership. Owner only.
        pub fn transfer_ownership(&mut self, new_owner: H256) {
            self.only_owner();
            assert!(
                new_owner != [0u8; 32],
                "WarpCollateral: new owner cannot be zero"
            );
            let previous_owner = self.owner.expect("WarpCollateral: no owner set");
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

        /// Take the route's reentrancy guard, or panic if it's held.
        ///
        /// The wrapped token, the Mailbox and anything they call can call
        /// back into the route before the call that reached them returns.
        /// `transfer_remote` measures custody before and after
        /// `transfer_from`, so the deposit of a nested `transfer_remote`
        /// that lands in between counts toward both checks: with a token
        /// that takes a fee on transfers, 100 locked tokens could back 110
        /// remote mints. Every entry point that calls another contract and
        /// changes state takes the guard before its first call:
        /// `transfer_remote`, `transfer_remote_from_contract`, `handle`,
        /// the three claims and `withdraw_dispatch_credit`. A call that
        /// panics is reverted, the guard with it.
        fn enter(&mut self) {
            // The VM tests build a copy of the route with
            // `--cfg hyperlane_dusk_unguarded_test` to show the attack this
            // check stops (`make warp-drc20-collateral-unguarded`). That copy
            // is never deployed.
            #[cfg(not(hyperlane_dusk_unguarded_test))]
            assert!(!self.entered, "WarpCollateral: reentrant call");
            self.entered = true;
        }

        /// Release the guard taken by [`Self::enter`].
        fn exit(&mut self) {
            self.entered = false;
        }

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
                .expect("WarpCollateral: fee credit query failed")
        }

        /// Quote dispatch with this route as the encoded sender.
        fn quote_dispatch(&self, destination: u32, router: H256, body: Vec<u8>) -> u64 {
            abi::call(
                self.mailbox,
                "quote_dispatch_for_contract",
                &(destination, router, body, Vec::<u8>::new(), self.hook),
            )
            .expect("WarpCollateral: dispatch quote failed")
        }

        /// Check an outbound transfer and return the router it goes to and
        /// its message body.
        fn outbound_message(
            &self,
            destination: u32,
            recipient: H256,
            amount: u64,
        ) -> (H256, Vec<u8>) {
            assert!(amount > 0, "WarpCollateral: amount must be > 0");
            assert!(
                recipient != [0u8; 32],
                "WarpCollateral: recipient cannot be zero"
            );
            let router = *self
                .enrolled_routers
                .get(&destination)
                .expect("WarpCollateral: no router enrolled for destination");
            (router, token_message::encode(recipient, amount))
        }

        /// Check an outbound transfer and quote its dispatch, before any
        /// DUSK or tokens move.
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

        /// Dispatch a transfer whose fee this route now holds: forward the
        /// fee to the Mailbox, lock the amount from `owner`, dispatch, and
        /// check that the dispatch spent exactly that fee.
        fn dispatch_outbound(&self, outbound: Outbound, owner: Account) -> MessageId {
            self.forward_dispatch_fee(outbound.fee);

            // Lock tokens: transfer_from(owner → this contract)
            let custody_before = self.collateral_balance();
            let _: () = abi::call(
                self.wrapped_token,
                "transfer_from",
                &TransferFromCall {
                    owner,
                    to: Account::Contract(abi::self_id()),
                    amount: outbound.amount,
                },
            )
            .expect("WarpCollateral: transfer_from failed");
            let custody_after = self.collateral_balance();
            assert_eq!(
                custody_after.checked_sub(custody_before),
                Some(outbound.amount),
                "WarpCollateral: transfer_from did not deliver exact collateral"
            );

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
            .expect("WarpCollateral: dispatch failed");
            assert_eq!(
                self.dispatch_credit(),
                outbound.credit_before,
                "WarpCollateral: dispatch must consume only caller-funded credit"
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

        /// Transfer DUSK this route holds for a dispatch to the Mailbox,
        /// which credits this route. The Mailbox takes no empty transfer.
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
                .expect("WarpCollateral: dispatch fee forwarding failed");
        }

        /// Panics if the caller is not the owner.
        fn only_owner(&self) {
            let owner = self.owner.expect("WarpCollateral: no owner set");
            assert!(
                caller::effective_caller() == owner,
                "WarpCollateral: caller is not the owner"
            );
        }

        /// Transfer and clear a pending balance to an authenticated account.
        fn claim_pending_to(&mut self, recipient: H256, account: Account) {
            let amount = self.pending_transfers.remove(&recipient).unwrap_or(0);
            assert!(amount > 0, "WarpCollateral: no pending transfers");
            self.pending_total = self
                .pending_total
                .checked_sub(amount)
                .expect("WarpCollateral: pending liability underflow");

            self.transfer_collateral_exact(account, amount);
            abi::emit(
                events::PendingTransferClaimed::TOPIC,
                events::PendingTransferClaimed { recipient, amount },
            );
        }

        /// Transfer collateral only when both sides report the exact movement.
        fn transfer_collateral_exact(&self, account: Account, amount: u64) {
            let custody_before = self.collateral_balance();
            let recipient_before = self.account_balance(account);
            let _: () = abi::call(
                self.wrapped_token,
                "transfer",
                &TransferCall {
                    to: account,
                    amount,
                },
            )
            .expect("WarpCollateral: transfer failed");
            let custody_after = self.collateral_balance();
            assert_eq!(
                custody_before.checked_sub(custody_after),
                Some(amount),
                "WarpCollateral: transfer did not release exact collateral"
            );
            let recipient_after = self.account_balance(account);
            assert_eq!(
                recipient_after.checked_sub(recipient_before),
                Some(amount),
                "WarpCollateral: transfer did not credit exact recipient amount"
            );
        }

        /// Ensure `amount` can be paid without consuming existing escrow.
        fn assert_unreserved_collateral(&self, amount: u64) {
            let balance = self.collateral_balance();
            let available = balance
                .checked_sub(self.pending_total)
                .expect("WarpCollateral: pending liability exceeds custody");
            assert!(
                available >= amount,
                "WarpCollateral: insufficient unreserved collateral"
            );
        }

        /// Query the wrapped token balance owned by this route.
        fn collateral_balance(&self) -> u64 {
            self.account_balance(Account::Contract(abi::self_id()))
        }

        fn account_balance(&self, account: Account) -> u64 {
            abi::call(self.wrapped_token, "balance_of", &BalanceOf { account })
                .expect("WarpCollateral: balance query failed")
        }
    }

    /// Decode a caller-supplied account key to the key its owner signs with.
    ///
    /// The archive check accepts any limbs in a public key. A recipient hash
    /// covers only the compressed encoding (`to_bytes`): x reduced mod p, the
    /// infinity flag and the sign of y. A Moonlight principal holds the raw
    /// limbs (`to_raw_bytes`). So a forged key can share a recipient's hash
    /// and still be paid to a principal nobody can sign for. Decoding the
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
            .expect("WarpCollateral: invalid account public key")
    }
}

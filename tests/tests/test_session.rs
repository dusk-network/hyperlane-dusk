// SPDX-License-Identifier: MIT OR Apache-2.0
//
// Adapted from the dusk-forge test-bridge test_session.rs.
// Provides a TestSession that deploys transfer + stake contracts and funds
// public accounts, so that integration tests can deploy and call Hyperlane
// contracts through Moonlight transactions.

use std::rc::Rc;

use dusk_core::abi::{
    ContractError, ContractId, Metadata, StandardBufSerializer, CONTRACT_ID_BYTES,
};
use dusk_core::plonk::PlonkVersion;
use dusk_core::signatures::bls::{PublicKey as AccountPublicKey, SecretKey as AccountSecretKey};
use dusk_core::stake::STAKE_CONTRACT;
use dusk_core::transfer::data::ContractCall;
use dusk_core::transfer::moonlight::AccountData;
use dusk_core::transfer::{Transaction, TRANSFER_CONTRACT};
use dusk_core::LUX;
use dusk_vm::host_queries::{set_host_query_policy, HardFork, HostQueryPolicy};
use dusk_vm::{execute, CallReceipt, ContractData, Error as VMError, ExecutionConfig, Session, VM};
use rkyv::bytecheck::CheckBytes;
use rkyv::ser::serializers::{BufferScratch, BufferSerializer, CompositeSerializer};
use rkyv::ser::Serializer;
use rkyv::validation::validators::DefaultValidator;
use rkyv::{check_archived_root, Archive, Deserialize, Infallible, Serialize};

const ZERO_ADDRESS: ContractId = ContractId::from_bytes([0; CONTRACT_ID_BYTES]);
const GAS_LIMIT: u64 = 0x10_000_000;
const CHAIN_ID: u8 = 0x1;
const CONFIG: ExecutionConfig = ExecutionConfig {
    gas_per_deploy_byte: 0u64,
    gas_per_blob: 0u64,
    min_deploy_points: 0u64,
    min_deploy_gas_price: 0u64,
    with_public_sender: true,
    with_blob: true,
    disable_wasm64: true,
    disable_wasm32: false,
    disable_3rd_party: false,
    disable_phoenix: true,
    with_reference_types: true,
    phoenix_refund_check: true,
    deploy_remaining_gas_check: true,
    charge_init_gas: true,
    withdrawal_nullifier_check: true,
};

/// VM Session with transfer + stake contracts deployed and funded accounts,
/// and the VM that holds its commits.
pub struct TestSession(pub Session, Rc<VM>);

impl TestSession {
    /// Deploy bytecode with maximum gas limit.
    pub fn deploy<'a, A, D>(
        &mut self,
        bytecode: &[u8],
        deploy_data: D,
    ) -> Result<ContractId, VMError>
    where
        A: 'a + for<'b> Serialize<StandardBufSerializer<'b>>,
        D: Into<ContractData<'a, A>>,
    {
        let _host_query_policy = set_host_query_policy(HostQueryPolicy::from_versions(
            PlonkVersion::V3,
            HardFork::Boreas,
        ));
        self.0
            .deploy::<A, (), D>(bytecode, deploy_data, u64::MAX)
            .map(|(contract_id, _)| contract_id)
    }

    /// Commits the session's state and returns a way to open sessions on it.
    /// Each starts from the same contracts and accounts, whatever the others
    /// did, so a transaction can be tried again from identical state.
    #[allow(dead_code)]
    pub fn fork(self) -> impl Fn() -> TestSession {
        let height = self.block_height();
        let TestSession(session, vm) = self;
        let root = session.commit().expect("Committing should succeed");
        move || {
            let session = vm
                .session(root, CHAIN_ID, height)
                .expect("Opening a session on the committed state should succeed");
            TestSession(session, Rc::clone(&vm))
        }
    }

    /// Returns the current block-height.
    #[allow(dead_code)]
    pub fn block_height(&self) -> u64 {
        rkyv_deserialize(self.0.meta(Metadata::BLOCK_HEIGHT).unwrap())
    }

    /// Sets a new block-height.
    #[allow(dead_code)]
    pub fn set_block_height(&mut self, block_height: u64) {
        let _ = self.0.set_meta(Metadata::BLOCK_HEIGHT, block_height);
    }

    /// The size of a contract's linear memory in bytes. It only grows.
    #[allow(dead_code)]
    pub fn memory_len(&mut self, contract: ContractId) -> u64 {
        let len = self
            .0
            .memory_len(contract)
            .expect("memory_len should succeed")
            .expect("the contract should exist");
        u64::try_from(len).expect("memory length fits u64")
    }

    /// Query the chain-id.
    fn chain_id(&self) -> u8 {
        rkyv_deserialize(self.0.meta(Metadata::CHAIN_ID).unwrap())
    }

    /// Query account data for a public key.
    pub fn account(&mut self, pk: &AccountPublicKey) -> Result<AccountData, VMError> {
        let _host_query_policy = set_host_query_policy(HostQueryPolicy::from_versions(
            PlonkVersion::V3,
            HardFork::Boreas,
        ));
        self.0
            .call(TRANSFER_CONTRACT, "account", pk, GAS_LIMIT)
            .map(|r| r.data)
    }

    /// Query the transfer contract for a contract's transparent DUSK balance.
    #[allow(dead_code)]
    pub fn contract_balance(&mut self, contract: &ContractId) -> Result<u64, VMError> {
        let _host_query_policy = set_host_query_policy(HostQueryPolicy::from_versions(
            PlonkVersion::V3,
            HardFork::Boreas,
        ));
        self.0
            .call(TRANSFER_CONTRACT, "contract_balance", contract, GAS_LIMIT)
            .map(|r| r.data)
    }

    /// Direct call (bypasses transfer contract, no gas, no auth).
    #[allow(dead_code)]
    pub fn direct_call<A, R>(
        &mut self,
        contract: ContractId,
        fn_name: &str,
        fn_arg: &A,
    ) -> Result<CallReceipt<R>, ContractError>
    where
        A: for<'b> Serialize<StandardBufSerializer<'b>>,
        A::Archived: for<'b> CheckBytes<DefaultValidator<'b>>,
        R: Archive,
        R::Archived: Deserialize<R, Infallible> + for<'b> CheckBytes<DefaultValidator<'b>>,
    {
        let _host_query_policy = set_host_query_policy(HostQueryPolicy::from_versions(
            PlonkVersion::V3,
            HardFork::Boreas,
        ));
        self.0
            .call::<_, R>(contract, fn_name, fn_arg, u64::MAX)
            .map_err(|e| match e {
                VMError::Panic(panic_msg) => ContractError::Panic(panic_msg),
                VMError::OutOfGas => ContractError::OutOfGas,
                _ => ContractError::Panic(format!("{e}")),
            })
    }

    /// [`Self::direct_call`] with arguments already serialized, for
    /// arguments too large for [`rkyv_serialize`]'s scratch space, such as
    /// long batches of calls. Returns the raw return value.
    #[allow(dead_code)]
    pub fn direct_call_raw(
        &mut self,
        contract: ContractId,
        fn_name: &str,
        fn_args: Vec<u8>,
    ) -> Result<CallReceipt<Vec<u8>>, ContractError> {
        self.query_raw(contract, fn_name, fn_args, u64::MAX)
    }

    /// A read-only query with the archived argument `fn_args`, as a node
    /// runs one over HTTP: a direct call with the block gas limit. Returns
    /// the raw reply and the gas spent.
    #[allow(dead_code)]
    pub fn query_raw(
        &mut self,
        contract: ContractId,
        fn_name: &str,
        fn_args: Vec<u8>,
        gas_limit: u64,
    ) -> Result<CallReceipt<Vec<u8>>, ContractError> {
        let _host_query_policy = set_host_query_policy(HostQueryPolicy::from_versions(
            PlonkVersion::V3,
            HardFork::Boreas,
        ));
        self.0
            .call_raw(contract, fn_name, fn_args, gas_limit)
            .map_err(|e| match e {
                VMError::Panic(panic_msg) => ContractError::Panic(panic_msg),
                VMError::OutOfGas => ContractError::OutOfGas,
                _ => ContractError::Panic(format!("{e}")),
            })
    }

    /// Call through the transfer contract (Moonlight tx, with auth).
    #[allow(dead_code)]
    pub fn call_public<A, R>(
        &mut self,
        sender_sk: &AccountSecretKey,
        contract: ContractId,
        fn_name: &str,
        fn_arg: &A,
    ) -> Result<CallReceipt<R>, ContractError>
    where
        A: for<'b> Serialize<StandardBufSerializer<'b>>,
        A::Archived: for<'b> CheckBytes<DefaultValidator<'b>>,
        R: Archive,
        R::Archived: Deserialize<R, Infallible> + for<'b> CheckBytes<DefaultValidator<'b>>,
    {
        self.call_public_with_deposit(sender_sk, contract, fn_name, fn_arg, 0)
    }

    /// Call through the transfer contract with an attached DUSK deposit.
    #[allow(dead_code)]
    pub fn call_public_with_deposit<A, R>(
        &mut self,
        sender_sk: &AccountSecretKey,
        contract: ContractId,
        fn_name: &str,
        fn_arg: &A,
        deposit: u64,
    ) -> Result<CallReceipt<R>, ContractError>
    where
        A: for<'b> Serialize<StandardBufSerializer<'b>>,
        A::Archived: for<'b> CheckBytes<DefaultValidator<'b>>,
        R: Archive,
        R::Archived: Deserialize<R, Infallible> + for<'b> CheckBytes<DefaultValidator<'b>>,
    {
        self.call_public_with(sender_sk, contract, fn_name, fn_arg, deposit, GAS_LIMIT)
    }

    /// Call through the transfer contract with the transaction's gas limit
    /// set to `gas_limit`, as a relayer or a user submits it. A call that
    /// needs more gas fails with `OutOfGas` and is charged the whole limit.
    #[allow(dead_code)]
    pub fn call_public_with_gas_limit<A, R>(
        &mut self,
        sender_sk: &AccountSecretKey,
        contract: ContractId,
        fn_name: &str,
        fn_arg: &A,
        gas_limit: u64,
    ) -> Result<CallReceipt<R>, ContractError>
    where
        A: for<'b> Serialize<StandardBufSerializer<'b>>,
        A::Archived: for<'b> CheckBytes<DefaultValidator<'b>>,
        R: Archive,
        R::Archived: Deserialize<R, Infallible> + for<'b> CheckBytes<DefaultValidator<'b>>,
    {
        self.call_public_with(sender_sk, contract, fn_name, fn_arg, 0, gas_limit)
    }

    /// [`Self::call_public_with_gas_limit`] with an attached DUSK deposit.
    /// A transaction that fails is charged its whole gas limit and gets its
    /// deposit back.
    #[allow(dead_code)]
    pub fn call_public_with_deposit_and_gas_limit<A, R>(
        &mut self,
        sender_sk: &AccountSecretKey,
        contract: ContractId,
        fn_name: &str,
        fn_arg: &A,
        deposit: u64,
        gas_limit: u64,
    ) -> Result<CallReceipt<R>, ContractError>
    where
        A: for<'b> Serialize<StandardBufSerializer<'b>>,
        A::Archived: for<'b> CheckBytes<DefaultValidator<'b>>,
        R: Archive,
        R::Archived: Deserialize<R, Infallible> + for<'b> CheckBytes<DefaultValidator<'b>>,
    {
        self.call_public_with(sender_sk, contract, fn_name, fn_arg, deposit, gas_limit)
    }

    /// Call through the transfer contract with arguments already serialized,
    /// for arguments too large for [`rkyv_serialize`]'s scratch space, such
    /// as long batches of calls. Returns the raw return value.
    #[allow(dead_code)]
    pub fn call_public_raw(
        &mut self,
        sender_sk: &AccountSecretKey,
        contract: ContractId,
        fn_name: &str,
        fn_args: Vec<u8>,
    ) -> Result<CallReceipt<Vec<u8>>, ContractError> {
        self.call_public_raw_with_deposit(sender_sk, contract, fn_name, fn_args, 0)
    }

    /// [`Self::call_public_raw`] with an attached DUSK deposit.
    #[allow(dead_code)]
    pub fn call_public_raw_with_deposit(
        &mut self,
        sender_sk: &AccountSecretKey,
        contract: ContractId,
        fn_name: &str,
        fn_args: Vec<u8>,
        deposit: u64,
    ) -> Result<CallReceipt<Vec<u8>>, ContractError> {
        let contract_call = ContractCall {
            contract,
            fn_name: String::from(fn_name),
            fn_args,
        };
        let receipt = self.execute_moonlight(sender_sk, None, 0, deposit, GAS_LIMIT, contract_call);
        match receipt.data {
            Ok(data) => Ok(CallReceipt {
                gas_limit: receipt.gas_limit,
                gas_spent: receipt.gas_spent,
                events: receipt.events,
                call_tree: receipt.call_tree,
                data,
            }),
            Err(e) => Err(e),
        }
    }

    fn call_public_with<A, R>(
        &mut self,
        sender_sk: &AccountSecretKey,
        contract: ContractId,
        fn_name: &str,
        fn_arg: &A,
        deposit: u64,
        gas_limit: u64,
    ) -> Result<CallReceipt<R>, ContractError>
    where
        A: for<'b> Serialize<StandardBufSerializer<'b>>,
        A::Archived: for<'b> CheckBytes<DefaultValidator<'b>>,
        R: Archive,
        R::Archived: Deserialize<R, Infallible> + for<'b> CheckBytes<DefaultValidator<'b>>,
    {
        let contract_call = ContractCall {
            contract,
            fn_name: String::from(fn_name),
            fn_args: rkyv_serialize(fn_arg),
        };

        let receipt = self.execute_moonlight(sender_sk, None, 0, deposit, gas_limit, contract_call);

        match receipt.data {
            Ok(serialized) => Ok(CallReceipt {
                gas_limit: receipt.gas_limit,
                gas_spent: receipt.gas_spent,
                events: receipt.events,
                call_tree: receipt.call_tree,
                data: rkyv_deserialize(&serialized),
            }),
            Err(e) => Err(e),
        }
    }

    /// Send `value` LUX from `sender_sk`'s account to `receiver` in a plain
    /// Moonlight transfer, with no contract call. Returns the gas it spent.
    #[allow(dead_code)]
    pub fn transfer(
        &mut self,
        sender_sk: &AccountSecretKey,
        receiver: &AccountPublicKey,
        value: u64,
    ) -> u64 {
        let receipt = self.execute_moonlight(
            sender_sk,
            Some(*receiver),
            value,
            0,
            GAS_LIMIT,
            None::<ContractCall>,
        );
        receipt
            .data
            .unwrap_or_else(|e| panic!("transfer should succeed: {e}"));
        receipt.gas_spent
    }

    /// Sign a Moonlight transaction with the sender's next nonce and execute
    /// it at a gas price of 1 LUX.
    fn execute_moonlight(
        &mut self,
        sender_sk: &AccountSecretKey,
        receiver: Option<AccountPublicKey>,
        value: u64,
        deposit: u64,
        gas_limit: u64,
        call: impl Into<Option<ContractCall>>,
    ) -> CallReceipt<Result<Vec<u8>, ContractError>> {
        let moonlight_pk = AccountPublicKey::from(sender_sk);

        let AccountData { nonce, .. } = self
            .account(&moonlight_pk)
            .expect("Getting the account should succeed");

        let transaction = Transaction::moonlight(
            sender_sk,
            receiver,
            value,
            deposit,
            gas_limit,
            LUX,
            nonce + 1,
            CHAIN_ID,
            call.into(),
        )
        .expect("Creating moonlight transaction should succeed");

        let _host_query_policy = set_host_query_policy(HostQueryPolicy::from_versions(
            PlonkVersion::V3,
            HardFork::Boreas,
        ));
        execute(&mut self.0, &transaction, &CONFIG)
            .unwrap_or_else(|e| panic!("Unspendable transaction due to '{e}'"))
    }
}

impl TestSession {
    /// Create a new test session with transfer + stake contracts and funded accounts.
    pub fn instantiate(public_pks: Vec<(&AccountPublicKey, u64)>) -> Self {
        let _host_query_policy = set_host_query_policy(HostQueryPolicy::from_versions(
            PlonkVersion::V3,
            HardFork::Boreas,
        ));
        let vm = VM::ephemeral().expect("Creating VM should succeed");
        let mut session = VM::genesis_session(&vm, 1);

        // Deploy transfer contract
        let transfer_contract = include_bytes!("genesis-contracts/transfer_contract.wasm");
        session
            .deploy::<_, (), _>(
                transfer_contract,
                ContractData::builder()
                    .owner(ZERO_ADDRESS.to_bytes())
                    .contract_id(TRANSFER_CONTRACT),
                GAS_LIMIT,
            )
            .expect("Deploying the transfer contract should succeed");

        // Deploy stake contract
        let stake_contract = include_bytes!("genesis-contracts/stake_contract.wasm");
        session
            .deploy::<_, (), _>(
                stake_contract,
                ContractData::builder()
                    .owner(ZERO_ADDRESS.to_bytes())
                    .contract_id(STAKE_CONTRACT),
                GAS_LIMIT,
            )
            .expect("Deploying the stake contract should succeed");

        // Fund public keys with DUSK
        for (&pk_to_fund, val) in &public_pks {
            session
                .call::<_, ()>(
                    TRANSFER_CONTRACT,
                    "add_account_balance",
                    &(pk_to_fund, *val),
                    GAS_LIMIT,
                )
                .expect("Add account balance should succeed");
        }

        let base = session.commit().expect("Committing should succeed");

        let mut session = TestSession(
            vm.session(base, CHAIN_ID, 1)
                .expect("Instantiating new session should succeed"),
            Rc::new(vm),
        );

        for (pk, value) in public_pks {
            let account = session
                .account(pk)
                .expect("Getting the account should succeed");
            assert_eq!(
                account.balance, value,
                "The account should own the specified value"
            );
            assert_eq!(account.nonce, 0);
        }

        assert_eq!(
            session.chain_id(),
            CHAIN_ID,
            "the chain id should be as expected"
        );

        session
    }
}

/// Deserialize using rkyv.
pub fn rkyv_deserialize<R>(serialized: impl AsRef<[u8]>) -> R
where
    R: Archive,
    R::Archived: Deserialize<R, Infallible> + for<'b> CheckBytes<DefaultValidator<'b>>,
{
    let ta = check_archived_root::<R>(serialized.as_ref()).expect("Failed to deserialize data");
    ta.deserialize(&mut Infallible)
        .expect("Failed to deserialize using rkyv")
}

/// Serialize using rkyv.
pub fn rkyv_serialize<A>(fn_arg: &A) -> Vec<u8>
where
    A: for<'b> Serialize<StandardBufSerializer<'b>>,
    A::Archived: for<'b> CheckBytes<DefaultValidator<'b>>,
{
    const SCRATCH_SPACE: usize = 1024;
    const PAGE_SIZE: usize = 0x1000;

    let mut sbuf = [0u8; SCRATCH_SPACE];
    let scratch = BufferScratch::new(&mut sbuf);
    let mut buffer = [0u8; PAGE_SIZE];
    let ser = BufferSerializer::new(&mut buffer[..]);
    let mut ser = CompositeSerializer::new(ser, scratch, Infallible);

    ser.serialize_value(fn_arg)
        .expect("Failed to rkyv serialize fn_arg");
    let pos = ser.pos();

    buffer[..pos].to_vec()
}

/// Assert that a contract call panicked with a specific message.
#[allow(dead_code)]
pub fn assert_contract_panic<R>(
    call_result: Result<CallReceipt<R>, ContractError>,
    expected_panic: &str,
) where
    R: Archive,
    R::Archived: Deserialize<R, Infallible> + for<'b> CheckBytes<DefaultValidator<'b>>,
{
    let contract_err = match call_result {
        Ok(_) => panic!("Contract call shouldn't pass"),
        Err(error) => error,
    };

    if let ContractError::Panic(panic_msg) = contract_err {
        assert_eq!(panic_msg, expected_panic);
    } else {
        panic!("Expected contract panic, got error: {contract_err}");
    }
}

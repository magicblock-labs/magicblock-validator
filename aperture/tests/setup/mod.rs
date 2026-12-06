#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]
#![allow(dead_code)]

use std::{sync::Arc, time::Duration};

use chainlink::ProdChainlink;
use config::config::aperture::ApertureConfig;
use engine::{Engine, testkit::TestEngine};
use keeper::testkit::{V42_ID, load_v42_lamports, signed_view, store_v42};
use magicblock_aperture::Aperture;
use solana_account::{AccountBuilder, AccountMode, AccountSharedData};
use solana_instruction::Instruction;
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_pubsub_client::nonblocking::pubsub_client::PubsubClient;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_signature::Signature;
use solana_signer::Signer;
use solana_transaction::Transaction;
use spl_token_2022::{
    extension::{
        BaseStateWithExtensionsMut, ExtensionType, PodStateWithExtensionsMut,
        scaled_ui_amount::ScaledUiAmountConfig,
    },
    pod::PodMint,
    state::{Account as TokenAccount, AccountState, Mint},
};
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, DropGuard};
use v42_calculator_interface::builder::Expr;

pub(crate) const TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
pub(crate) const TOKEN_2022_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb");
pub(crate) const NATIVE_MINT: Pubkey =
    Pubkey::from_str_const("So11111111111111111111111111111111111111112");
pub(crate) const PROGRAM_ID: Pubkey = V42_ID;
pub(crate) const REMOTE_ACCOUNT_CLAIMS_HEADER: &str = "X-MB-Remote-Account-Claims";

pub(crate) fn remote_account_claims_header(response: &reqwest::Response) -> u64 {
    response
        .headers()
        .get(REMOTE_ACCOUNT_CLAIMS_HEADER)
        .expect("remote account claims header should be present")
        .to_str()
        .expect("remote account claims header should be valid ASCII")
        .parse::<u64>()
        .expect("remote account claims header should be an integer")
}

pub(crate) fn transfer(from: Pubkey, to: Pubkey, amount: u64) -> Instruction {
    let delta = i64::try_from(amount).expect("test transfer fits i64");
    v42_calculator_interface::builder::transfer(from, to, delta)
}

pub(crate) struct RpcTestEnv {
    cancel: DropGuard,
    server: JoinHandle<()>,
    pub engine: TestEngine,
    pub rpc: RpcClient,
    pub pubsub: PubsubClient,
}

fn chainlink(engine: &Engine) -> Arc<ProdChainlink> {
    Arc::new(ProdChainlink::try_new(engine.clone(), None).expect("create chainlink"))
}

impl RpcTestEnv {
    pub(crate) const TRANSFER_AMOUNT: u64 = 1_000;
    pub(crate) const TOKEN_AMOUNT: u64 = 10_000_000_000;

    pub(crate) async fn new() -> Self {
        Self::with_engine(TestEngine::new().await).await
    }

    pub(crate) async fn with_engine(engine: TestEngine) -> Self {
        let cancel = CancellationToken::new();
        let server = Aperture::bind(
            &ApertureConfig {
                listen: "127.0.0.1:0".parse().expect("test listen address"),
                ..Default::default()
            },
            (*engine).clone(),
            chainlink(&engine),
            Duration::from_millis(100),
            cancel.clone(),
        )
        .await
        .expect("initialize aperture test server");
        let rpc_url = format!("http://{}", server.http_addr());
        let pubsub_url = format!("ws://{}", server.ws_addr());
        let server = tokio::spawn(server.run());

        Self {
            engine,
            rpc: RpcClient::new(rpc_url),
            pubsub: PubsubClient::new(&pubsub_url).await.expect("connect to aperture pubsub"),
            cancel: cancel.drop_guard(),
            server,
        }
    }

    /// Stops RPC tasks and Engine before releasing their temporary storage.
    pub(crate) async fn close(self) {
        drop(self.cancel);
        self.pubsub.shutdown().await.expect("close aperture pubsub client");
        self.server.await.expect("aperture server shuts down");
        self.engine.close().await;
    }

    /// Builds the client-side Solana envelope used at the JSON-RPC boundary.
    pub(crate) fn rpc_transaction(&self, ixs: &[Instruction]) -> Transaction {
        let payer = self.engine.signer();
        Transaction::new_signed_with_payer(
            ixs,
            Some(&payer.pubkey()),
            &[payer],
            self.engine.blockhash(),
        )
    }

    /// Creates two v42 accounts and a client-side transfer between them.
    pub(crate) fn rpc_transfer(&self, amount: u64) -> (Transaction, Pubkey, Pubkey) {
        let sender = store_v42(&self.engine, 0, AccountMode::Magic);
        let recipient = store_v42(&self.engine, 0, AccountMode::Magic);
        let ix = transfer(sender, recipient, amount);
        (self.rpc_transaction(&[ix]), sender, recipient)
    }

    /// Executes the standard v42 write used by RPC history and notification tests.
    pub(crate) async fn execute_write(&self) -> Signature {
        let output = store_v42(&self.engine, 0, AccountMode::Magic);
        let (signature, view) = signed_view(&self.engine, None, Expr::lit(42).compose(output, &[]));
        self.engine
            .transaction(view)
            .expect("compose transaction view")
            .execute()
            .await
            .expect("engine available")
            .expect("v42 write succeeds");
        signature
    }

    pub(crate) async fn execute_failing_transfer(&self) -> Signature {
        let sender = store_v42(&self.engine, 0, AccountMode::Magic);
        let recipient = store_v42(&self.engine, 0, AccountMode::Magic);
        let amount = load_v42_lamports(&self.engine, sender).expect("stored balance") + 1;
        let (signature, view) =
            signed_view(&self.engine, None, transfer(sender, recipient, amount));
        let result = self
            .engine
            .transaction(view)
            .expect("compose transaction view")
            .execute()
            .await
            .expect("engine available");
        assert!(result.is_err(), "underfunded transfer must fail");
        signature
    }

    pub(crate) fn create_token_account(&self, mint: Pubkey, owner: Pubkey) -> Pubkey {
        if self.engine.get_account(mint).is_none() {
            let mut data = vec![0; Mint::LEN];
            Mint::pack(
                Mint {
                    mint_authority: None.into(),
                    supply: Self::TOKEN_AMOUNT,
                    decimals: 9,
                    is_initialized: true,
                    freeze_authority: None.into(),
                },
                &mut data,
            )
            .expect("pack token mint");
            self.store(mint, TOKEN_PROGRAM_ID, data);
        }

        let mut data = vec![0; TokenAccount::LEN];
        TokenAccount::pack(
            TokenAccount {
                mint,
                owner,
                amount: Self::TOKEN_AMOUNT,
                delegate: Some(owner).into(),
                state: AccountState::Initialized,
                is_native: None.into(),
                delegated_amount: Self::TOKEN_AMOUNT,
                close_authority: None.into(),
            },
            &mut data,
        )
        .expect("pack token account");
        let key = Pubkey::new_unique();
        self.store(key, TOKEN_PROGRAM_ID, data);
        key
    }

    /// Stores a Token-2022 mint carrying a scaled UI amount multiplier, plus an
    /// account holding [`Self::TOKEN_AMOUNT`] of it.
    pub(crate) fn create_scaled_ui_token_account(&self, owner: Pubkey, multiplier: f64) -> Pubkey {
        let mint = Pubkey::new_unique();
        let len =
            ExtensionType::try_calculate_account_len::<PodMint>(&[ExtensionType::ScaledUiAmount])
                .expect("calculate scaled ui amount mint length");
        let mut data = vec![0; len];
        {
            let mut state = PodStateWithExtensionsMut::<PodMint>::unpack_uninitialized(&mut data)
                .expect("unpack uninitialized mint");
            let config = state
                .init_extension::<ScaledUiAmountConfig>(true)
                .expect("init scaled ui amount extension");
            config.multiplier = multiplier.into();
            config.new_multiplier = multiplier.into();
            state.base.decimals = 9;
            state.base.is_initialized = true.into();
            state.base.supply = Self::TOKEN_AMOUNT.into();
            state.init_account_type().expect("init mint account type");
        }
        self.store(mint, TOKEN_2022_PROGRAM_ID, data);
        self.store_token_account(mint, owner, TOKEN_2022_PROGRAM_ID)
    }

    /// Stores an account holding wrapped SOL without storing the native mint, which
    /// the validator has no reason to clone.
    pub(crate) fn create_native_token_account(&self, owner: Pubkey) -> Pubkey {
        self.store_token_account(NATIVE_MINT, owner, TOKEN_PROGRAM_ID)
    }

    fn store_token_account(&self, mint: Pubkey, owner: Pubkey, program: Pubkey) -> Pubkey {
        let mut data = vec![0; TokenAccount::LEN];
        TokenAccount::pack(
            TokenAccount {
                mint,
                owner,
                amount: Self::TOKEN_AMOUNT,
                delegate: None.into(),
                state: AccountState::Initialized,
                is_native: None.into(),
                delegated_amount: 0,
                close_authority: None.into(),
            },
            &mut data,
        )
        .expect("pack token account");
        let key = Pubkey::new_unique();
        self.store(key, program, data);
        key
    }

    fn store(&self, key: Pubkey, owner: Pubkey, data: Vec<u8>) {
        let account: AccountSharedData = AccountBuilder::default()
            .lamports(Self::TOKEN_AMOUNT)
            .owner(owner)
            .data(data)
            .mode(AccountMode::Magic)
            .build();
        self.engine.accounts().store(&[(key, account)]).expect("store test account");
    }
}

use std::sync::Arc;

use super::error::Error;
use super::serialize::ProtoStream;
pub use super::types::DartFuture;
pub use super::types::DartSyncFuture;

pub use super::types::{CryptoConfig, ImportIdentityState};
pub use super::{error::SbResult, mdns::HostRecord};
pub use crate::crypto::SessionState;
use crate::crypto::{CryptoMessageWrapper, EncodeB64, KxSession, Session};

pub use crate::api::proto::{PairingSynAck, SbEvent};
use crate::connection::SessionTrait;
pub use crate::response::{Identity, Message};
use crate::types::{Ack, CryptoMessage, PairingRequest};
use base64::{engine::general_purpose::URL_SAFE, Engine as _};
use bip39::Mnemonic;
use chrono::NaiveDateTime;
use dryoc::constants::CRYPTO_GENERICHASH_BYTES_MIN;
use dryoc::generichash::{GenericHash, Key};
use dryoc::keypair::StackKeyPair as KeyPair;
use dryoc::kx::PublicKey;
use dryoc::types::StackByteArray;
pub use flutter_rust_bridge::{frb, DartFnFuture};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
pub use tokio::sync::RwLock;
use uuid::Uuid;
type SbSessionInner = Arc<RwLock<dyn SessionTrait + Send + Sync>>;
pub struct SbSession(pub(crate) SbSessionInner);

impl Clone for SbSession {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

pub use async_trait::async_trait;

pub trait ProtoStreamTrait {
    fn try_pair_confirm(
        self: Box<Self>,
        session: TryPairConfirm,
        accept: bool,
    ) -> DartSyncFuture<'static, SbResult<SbSession>>;
}

pub struct PairingSession {
    pub coin: Vec<String>,
    pub(crate) state: SessionState,
    pub session: Uuid,
    pub(crate) kx_session: KxSession,
    pub(crate) ephemeral: KeyPair,
    pub(crate) remotekey: PublicKey,

    pub(crate) stream: Box<dyn ProtoStreamTrait + Send + Sync>,
}

pub struct TryPairConfirm {
    pub(crate) state: SessionState,
    pub(crate) session: Uuid,
    pub(crate) kx_session: KxSession,
    pub(crate) ephemeral: KeyPair,
    pub(crate) remotekey: PublicKey,
}

#[frb(non_opaque)]
pub struct PairResult {
    pub remotekey: String,
    pub session: SbSession,
}

impl PairingSession {
    pub async fn try_pair_confirm(self, accept: bool) -> anyhow::Result<PairResult> {
        let remotekey = URL_SAFE.encode(&self.remotekey);
        let confirm = TryPairConfirm {
            state: self.state,
            session: self.session,
            kx_session: self.kx_session,
            ephemeral: self.ephemeral,
            remotekey: self.remotekey,
        };
        let s = self.stream.try_pair_confirm(confirm, accept).await?;
        s.on_connect().await;
        Ok(PairResult {
            session: s,
            remotekey,
        })
    }
}

#[frb(non_opaque)]
pub enum PairStatus {
    Paired(SbSession),
    NotPaired(PairingSession),
}

impl From<PairingSession> for TryPairConfirm {
    fn from(value: PairingSession) -> Self {
        TryPairConfirm {
            state: value.state,
            session: value.session,
            kx_session: value.kx_session,
            ephemeral: value.ephemeral,
            remotekey: value.remotekey,
        }
    }
}

impl HostRecord {
    pub async fn connect(&self, state: CryptoConfig) -> anyhow::Result<Option<SbSession>> {
        let proto = self.clone().connect_impl().await?;

        if let Some(session) = proto.key_exchange(SessionState::from_b64(state)?).await? {
            let sb_session = SbSession(Arc::new(RwLock::new(session)));
            sb_session.on_connect().await;
            Ok(Some(sb_session))
        } else {
            Ok(None)
        }
    }

    pub async fn try_pair(
        &self,
        state: CryptoConfig,
        app_name: String,
        on_connect: impl Fn(Option<SbSession>) -> DartFnFuture<()> + Send + Sync + 'static,
    ) -> anyhow::Result<PairStatus> {
        let mut proto = self.clone().connect_impl().await?;
        proto.on_connect = Some(Box::new(on_connect));
        let v = proto
            .try_pair(SessionState::from_b64(state)?, app_name)
            .await?;

        Ok(v)
    }

    pub async fn pair(
        &self,
        state: CryptoConfig,
        app_name: String,
        cb: impl FnOnce(Vec<String>) -> DartFnFuture<bool>,
    ) -> anyhow::Result<SbSession> {
        let proto = self.clone().connect_impl().await?;
        let session = proto
            .pair(SessionState::from_b64(state)?, app_name, |mn| async move {
                Ok(cb(mn.words().map(|v| v.to_owned()).collect()).await)
            })
            .await?;

        Ok(SbSession(Arc::new(RwLock::new(session))))
    }
}

impl SbSession {
    pub async fn set_on_connect(
        &self,
        on_connect: impl Fn(Option<SbSession>) -> DartFnFuture<()> + Send + Sync + Sized + 'static,
    ) {
        self.0.write().await.set_on_connect(Box::new(on_connect))
    }

    pub async fn on_connect(&self) {
        if let Some(on_connect) = self.0.read().await.on_connect() {
            on_connect(Some(self.clone())).await;
        }
    }

    pub async fn get_identity(&self, id: Option<Uuid>) -> anyhow::Result<Vec<Identity>> {
        Ok(self.0.write().await.get_identity(id).await?)
    }

    pub async fn is_closed(&self) -> anyhow::Result<bool> {
        Ok(self.0.write().await.is_closed().await?)
    }

    pub async fn disconnect(&self) {
        if let Some(on_connect) = self.0.read().await.on_connect() {
            on_connect(None).await
        }
    }

    pub async fn get_events(
        &self,
        block: bool,
        count: Option<u32>,
    ) -> anyhow::Result<Vec<SbEvent>> {
        Ok(self.0.write().await.get_events(block, count).await?)
    }

    pub async fn get_messages<'a>(
        &self,
        application: String,
        limit: Option<i32>,
    ) -> anyhow::Result<Vec<Message>> {
        Ok(self
            .0
            .write()
            .await
            .get_messages(application, limit)
            .await?)
    }

    pub async fn send_messages<'a>(
        &self,
        messages: Vec<Message>,
        sign_identity: Option<Uuid>,
    ) -> anyhow::Result<()> {
        Ok(self
            .0
            .write()
            .await
            .send_messages(messages, sign_identity)
            .await?)
    }

    pub async fn initiate_identity_import<'a>(
        &'a self,
        id: Option<Uuid>,
    ) -> anyhow::Result<ImportIdentityState> {
        Ok(self.0.write().await.initiate_identity_import(id).await?)
    }

    pub async fn get_messages_send_date<'a>(
        &'a self,
        application: String,
        limit: Option<i32>,
        start_date: Option<NaiveDateTime>,
        end_date: Option<NaiveDateTime>,
    ) -> anyhow::Result<Vec<Message>> {
        Ok(self
            .0
            .write()
            .await
            .get_messages_send_date(application, limit, start_date, end_date)
            .await?)
    }

    pub async fn get_messages_recieve_date<'a>(
        &'a self,
        application: String,
        limit: Option<i32>,
        start_date: Option<NaiveDateTime>,
        end_date: Option<NaiveDateTime>,
    ) -> anyhow::Result<Vec<Message>> {
        Ok(self
            .0
            .write()
            .await
            .get_messages_recieve_date(application, limit, start_date, end_date)
            .await?)
    }
}

impl<A> ProtoStreamTrait for ProtoStream<A>
where
    A: Unpin + Send + AsyncReadExt + AsyncWriteExt + Sync + 'static,
{
    fn try_pair_confirm(
        mut self: Box<Self>,
        session: TryPairConfirm,
        accept: bool,
    ) -> DartSyncFuture<'static, SbResult<SbSession>> {
        Box::pin(async move {
            if accept {
                let mut ack = PairingSynAck::default();
                ack.success = true;
                self.write_message(
                    CryptoMessageWrapper::new_message(&ack, session.kx_session.rx_as_array(), 1)?
                        .message(),
                )
                .await?;

                // PairingRequest and SynAck used tx nonces 0 and 1, Ack used rx nonce 0
                Ok(SbSession(Arc::new(RwLock::new(Session {
                    session: session.session,
                    session_keys: session.kx_session,
                    ephemeral: session.ephemeral,
                    state: SessionState {
                        kp: session.state.kp,
                        remotekey: Some(session.remotekey),
                    },
                    stream: *self,
                    tx_nonce: 2,
                    rx_nonce: 1,
                }))))
            } else {
                let mut ack = PairingSynAck::default();
                ack.success = false;
                ack.message = "pairing request rejected".to_owned();
                self.write_message(
                    CryptoMessageWrapper::new_message(&ack, session.kx_session.rx_as_array(), 1)?
                        .message(),
                )
                .await?;
                return Err(Error::PairingFailed);
            }
        })
    }
}

impl<A> ProtoStream<A>
where
    A: Unpin + Send + AsyncReadExt + AsyncWriteExt + Send + Sync + 'static,
{
    pub async fn try_pair(mut self, state: SessionState, app_name: String) -> SbResult<PairStatus> {
        let h = self.handshake(&state).await?;
        let s = h.session_keys;
        let ack_remote_key = h.remotekey;

        if let Some(remotekey) = state.remotekey {
            Ok(PairStatus::Paired(SbSession(Arc::new(RwLock::new(
                Session {
                    session: h.session_id,
                    session_keys: s,
                    ephemeral: h.ephemeral,
                    state: SessionState {
                        kp: state.kp,
                        remotekey: Some(remotekey),
                    },
                    stream: self,
                    tx_nonce: 0,
                    rx_nonce: 0,
                },
            )))))
        } else {
            let mut pr = PairingRequest::default();
            pr.name = app_name;
            pr.session = h.header;
            let pr = CryptoMessageWrapper::new_message(&pr, s.rx_as_array(), 0)?;
            self.write_message(pr.message()).await?;

            let fingerprint: StackByteArray<{ CRYPTO_GENERICHASH_BYTES_MIN }> =
                GenericHash::hash(&state.kp.public_key, None::<&Key>).unwrap();
            let words = Mnemonic::from_entropy(fingerprint.as_ref())?;

            let v: CryptoMessage = self.read_message().await?;

            let v = CryptoMessageWrapper::new(v);

            let v: Ack = v.decrypt(s.tx_as_array(), 0)?;

            log::info!("got ack {}", v.success);

            if !v.success {
                return Err(Error::PairingFailed);
            }

            Ok(PairStatus::NotPaired(PairingSession {
                session: h.session_id,
                kx_session: s,
                ephemeral: h.ephemeral,
                state: SessionState {
                    kp: state.kp,
                    remotekey: state.remotekey,
                },
                coin: words.words().map(|v| v.to_owned()).collect(),
                remotekey: ack_remote_key,
                stream: Box::new(self),
            }))
        }
    }
}

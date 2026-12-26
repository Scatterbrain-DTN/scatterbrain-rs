use dryoc::{
    classic::crypto_sign::{crypto_sign_detached, crypto_sign_verify_detached},
    constants::{CRYPTO_KX_SESSIONKEYBYTES, CRYPTO_SECRETBOX_NONCEBYTES, CRYPTO_SIGN_BYTES},
    dryocsecretbox::{DryocSecretBox, VecBox},
    keypair::StackKeyPair as KeyPair,
    sign::{PublicKey, SecretKey, SigningKeyPair},
    types::{ByteArray, StackByteArray},
};
#[cfg(feature = "flutter")]
use flutter_rust_bridge::frb;

use base64::{engine::general_purpose::URL_SAFE, Engine as _};
use prost::{bytes::Buf, Message};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use serde::{Deserialize, Serialize};

use crate::{
    api::proto::{ApiHeader, CryptoMessage},
    error::{Error, SbResult},
    serialize::{ProtoStream, ToUuid},
    types::{CryptoConfig, GetType},
};
#[cfg_attr(feature = "flutter", frb(ignore))]
pub trait EncodeB64<T>
where
    Self: Sized,
{
    fn b64(&self) -> T;
    fn from_b64(val: T) -> SbResult<Self>;
}

#[derive(Serialize, Deserialize, Clone)]
#[cfg_attr(feature = "flutter", frb(opaque))]
pub struct SessionState {
    /// Long-term ed25519 identity key, used only to sign/verify the ephemeral kx keys
    pub kp: SigningKeyPair<PublicKey, SecretKey>,
    pub remotekey: Option<PublicKey>,
}

#[cfg_attr(feature = "flutter", frb(ignore))]
impl EncodeB64<CryptoConfig> for SessionState {
    fn b64(&self) -> CryptoConfig {
        let secretkey = URL_SAFE.encode(&self.kp.secret_key);
        let pubkey = URL_SAFE.encode(&self.kp.public_key);
        let remotekey = self.remotekey.as_ref().map(|v| URL_SAFE.encode(v));
        CryptoConfig {
            secretkey,
            pubkey,
            remotekey,
        }
    }

    fn from_b64(val: CryptoConfig) -> SbResult<Self> {
        let secretkey = URL_SAFE
            .decode(&val.secretkey)
            .map_err(|_| Error::Crypto("failed to parse base64".to_owned()))?;
        let pubkey = URL_SAFE
            .decode(&val.pubkey)
            .map_err(|_| Error::Crypto("failed to parse base64".to_owned()))?;
        let remotekey = val
            .remotekey
            .map(|v| {
                URL_SAFE
                    .decode(&v)
                    .map_err(|_| Error::Crypto("failed to parse base64".to_owned()))
            })
            .transpose()?;
        Ok(Self {
            kp: SigningKeyPair {
                secret_key: secretkey
                    .as_slice()
                    .try_into()
                    .map_err(|_| Error::Crypto("Secret key wrong size".to_owned()))?,

                public_key: pubkey
                    .as_slice()
                    .try_into()
                    .map_err(|_| Error::Crypto("Public key wrong size".to_owned()))?,
            },
            remotekey: remotekey
                .map(|k| {
                    Ok::<PublicKey, Error>(
                        k.as_slice()
                            .try_into()
                            .map_err(|_| Error::Crypto("Public key wrong size".to_owned()))?,
                    )
                })
                .transpose()?,
        })
    }
}

impl Default for SessionState {
    fn default() -> Self {
        let kp = SigningKeyPair::gen_with_defaults();
        Self {
            kp,
            remotekey: None,
        }
    }
}

pub type KxSession =
    dryoc::kx::Session<StackByteArray<{ dryoc::constants::CRYPTO_KX_SESSIONKEYBYTES }>>;

pub struct Session<A> {
    pub session: Uuid,
    pub session_keys: KxSession,
    /// Per-session ephemeral kx keypair used to derive session_keys
    pub ephemeral: KeyPair,
    pub state: SessionState,
    pub stream: ProtoStream<A>,
    /// Nonce for the next outgoing message, starts at zero
    pub tx_nonce: u64,
    /// Expected nonce for the next incoming message, starts at zero
    pub rx_nonce: u64,
}

/// Sign `a || b` with a long-term ed25519 key
pub fn sign_concat(
    kp: &SigningKeyPair<PublicKey, SecretKey>,
    a: &[u8],
    b: &[u8],
) -> SbResult<Vec<u8>> {
    let message = [a, b].concat();
    let mut sig = [0u8; CRYPTO_SIGN_BYTES];
    crypto_sign_detached(&mut sig, &message, kp.secret_key.as_array())?;
    Ok(sig.to_vec())
}

/// Verify a detached ed25519 signature over `a || b`
pub fn verify_concat(remote: &PublicKey, sig: &[u8], a: &[u8], b: &[u8]) -> SbResult<()> {
    let message = [a, b].concat();
    let sig: &[u8; CRYPTO_SIGN_BYTES] = sig
        .try_into()
        .map_err(|_| Error::Crypto("Signature wrong size".to_owned()))?;
    crypto_sign_verify_detached(sig, &message, remote.as_array())
        .map_err(|e| Error::Crypto(format!("Invalid signature: {e}")))
}

impl<A> Session<A>
where
    A: Unpin + Send + AsyncReadExt + AsyncWriteExt,
{
    pub fn is_disconnected(&self) -> bool {
        self.stream.is_disconnected
    }

    pub fn get_header(&self) -> ApiHeader {
        ApiHeader {
            session: Some(self.session.as_proto()),
            stream: None,
        }
    }

    pub async fn write_crypto<M>(&mut self, message: M) -> SbResult<()>
    where
        M: Message + GetType + Default,
    {
        let cm = CryptoMessageWrapper::new_message(
            &message,
            self.session_keys.tx_as_array(),
            self.tx_nonce,
        )?;
        self.tx_nonce += 1;
        self.stream.write_message(cm.message()).await
    }

    pub async fn read_crypto<M>(&mut self) -> SbResult<M>
    where
        M: Message + GetType + Default,
    {
        let cm: CryptoMessage = self.stream.read_message().await?;
        let w = CryptoMessageWrapper::new(cm);
        let m = w.decrypt(self.session_keys.rx_as_array(), self.rx_nonce)?;
        self.rx_nonce += 1;
        Ok(m)
    }
}

pub fn hash_as_uuid(bytes: &[u8]) -> SbResult<Uuid> {
    let lower: [u8; 8] = bytes[..8].try_into()?;
    let upper: [u8; 8] = bytes[8..16].try_into()?;
    let lower = u64::from_be_bytes(lower);
    let upper = u64::from_be_bytes(upper);

    Ok(Uuid::from_u64_pair(upper, lower))
}

pub struct CryptoMessageWrapper(CryptoMessage);

/// Expand a counter nonce to a secretbox nonce: big-endian u64 followed by zeros
fn nonce_bytes(nonce: u64) -> [u8; CRYPTO_SECRETBOX_NONCEBYTES] {
    let mut n = [0u8; CRYPTO_SECRETBOX_NONCEBYTES];
    n[..8].copy_from_slice(&nonce.to_be_bytes());
    n
}

impl CryptoMessageWrapper {
    pub fn new(cm: CryptoMessage) -> Self {
        Self(cm)
    }

    pub fn message(&self) -> &'_ CryptoMessage {
        &self.0
    }

    pub fn new_message<M>(
        message: &M,
        key: &[u8; CRYPTO_KX_SESSIONKEYBYTES],
        nonce: u64,
    ) -> SbResult<Self>
    where
        M: Message + GetType + Default + Send,
    {
        let n = nonce_bytes(nonce);
        let mut m = Vec::new();
        ProtoStream::new(&mut m).write_message_sync(message)?;
        assert_ne!(m.len(), 0);
        let m = DryocSecretBox::encrypt_to_vecbox(&m, &n, key.as_array());
        let m = m.to_vec();
        Ok(Self(CryptoMessage {
            nonce,
            encrypted: m,
        }))
    }

    pub fn decrypt<M>(
        self,
        key: &[u8; CRYPTO_KX_SESSIONKEYBYTES],
        expected_nonce: u64,
    ) -> SbResult<M>
    where
        M: Message + GetType + Default + Send,
    {
        if self.0.nonce != expected_nonce {
            return Err(Error::Crypto(format!(
                "Nonce mismatch: expected {} got {}",
                expected_nonce, self.0.nonce
            )));
        }
        let nonce = nonce_bytes(self.0.nonce);
        let bytes = VecBox::from_bytes(&self.0.encrypted)
            .map_err(|_| Error::Crypto("Decrypt vecbox failed".to_owned()))?;

        let bytes = bytes
            .decrypt_to_vec(&nonce, key.as_array())
            .map_err(|_| Error::Crypto("Decrypt failed".to_owned()))?;
        let mut m = ProtoStream::new(bytes.reader());
        Ok(m.read_message_sync()?)
    }
}

#[cfg(test)]
mod tests {
    use super::{hash_as_uuid, *};
    use crate::api::proto::{ack::AckMaybeMessage, Ack};

    #[test]
    fn crypto_message() {
        let m = Ack {
            success: true,
            status: 100,
            ack_maybe_message: Some(AckMaybeMessage::Text("()".to_owned())),
        };

        let kp = KeyPair::gen_with_defaults();
        let remote = KeyPair::gen_with_defaults();

        let key: KxSession = dryoc::kx::Session::new_client(&kp, &remote.public_key).unwrap();

        let cm =
            CryptoMessageWrapper::new_message(&m, key.tx_as_array(), 5).expect("failed to encrypt");
        let bad = CryptoMessageWrapper::new(cm.message().clone());
        assert!(bad.decrypt::<Ack>(key.tx_as_array(), 4).is_err());
        let nm: Ack = cm.decrypt(key.tx_as_array(), 5).expect("failed to decrypt");
        assert!(nm.success);
        assert_eq!(m, nm);
    }

    #[test]
    fn hash_as_uuid_test() {
        let bytes = [
            0x1, 0x2, 0x3, 0x4, 0x5, 0x6, 0x7, 0x8, 0x1, 0x2, 0x3, 0x4, 0x5, 0x6, 0x7, 0x8, 0x1,
            0x2, 0x3, 0x4, 0x5, 0x6, 0x7, 0x8, 0x1, 0x2, 0x3, 0x4, 0x5, 0x6, 0x7, 0x8,
        ];

        let uuid = hash_as_uuid(&bytes).expect("failed to generate uuid");

        let nuuid = Uuid::parse_str("01020304-0506-0708-0102-030405060708").unwrap();
        assert_eq!(uuid.to_string(), nuuid.to_string())
    }
}

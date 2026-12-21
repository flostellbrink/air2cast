//! Receiver side of AirPlay 2 pairing (HomeKit pair-setup and pair-verify)
//! and the encryption of the connections that follow.
//!
//! Each `POST /pair-setup` or `POST /pair-verify` body goes to
//! [`PairSetup::handle`] or [`PairVerify::handle`] on a state machine that
//! lives as long as the RTSP connection. The returned bytes are the response
//! body. When the exchange completes, [`ChannelCipher`] takes over the
//! connection using the shared secret.

use std::collections::BTreeMap;
use std::fmt;

use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::agreement::{self, EphemeralPrivateKey, UnparsedPublicKey, X25519};
use ring::hkdf;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair};

use super::srp;
use super::tlv::{
    self, ENCRYPTED_DATA, ERROR, FLAGS, IDENTIFIER, METHOD, PROOF, PUBLIC_KEY, SALT,
    SIGNATURE, STATE, Tlv,
};

const SRP_USER: &[u8] = b"Pair-Setup";
const METHOD_PAIR_SETUP: u8 = 0;
const FLAG_TRANSIENT: u8 = 0x10;
const ERROR_UNKNOWN: u8 = 1;
const ERROR_AUTHENTICATION: u8 = 2;
const TAG_LEN: usize = 16;
const MAX_FRAME: usize = 1024;

/// Long-term public keys of paired controllers, by pairing identifier. The
/// caller decides whether and where to persist them.
pub type Controllers = BTreeMap<String, [u8; 32]>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The message is not valid TLV8 or lacks a required item.
    Malformed,
    /// The message does not fit the current step of the exchange.
    UnexpectedState,
    /// A proof, signature or authentication tag did not verify.
    Authentication,
    /// The controller has not completed pair-setup with this receiver.
    UnknownController,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed => "malformed pairing message",
            Self::UnexpectedState => "pairing message out of order",
            Self::Authentication => "pairing authentication failed",
            Self::UnknownController => "controller is not paired",
        })
    }
}

impl std::error::Error for Error {}

impl From<tlv::Truncated> for Error {
    fn from(_: tlv::Truncated) -> Self {
        Self::Malformed
    }
}

/// A refused pairing request. `response` is the TLV8 body that tells the
/// controller about the failure; the exchange starts over afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub error: Error,
    pub response: Vec<u8>,
}

impl Rejection {
    fn new(error: Error, request_state: Option<u8>) -> Self {
        let code = match error {
            Error::Authentication | Error::UnknownController => ERROR_AUTHENTICATION,
            Error::Malformed | Error::UnexpectedState => ERROR_UNKNOWN,
        };
        let state = request_state.map_or(2, |s| s.wrapping_add(1));
        let response = Tlv::new()
            .with(STATE, &[state])
            .with(ERROR, &[code])
            .encode();
        Self { error, response }
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for Rejection {}

/// The receiver's long-term Ed25519 key and pairing identifier.
pub struct Identity {
    id: String,
    seed: [u8; 32],
    key: Ed25519KeyPair,
}

impl Identity {
    pub fn generate(id: impl Into<String>) -> Self {
        Self::from_seed(id, random())
    }

    /// Restores an identity from the seed that [`Identity::seed`] returned.
    pub fn from_seed(id: impl Into<String>, seed: [u8; 32]) -> Self {
        let key = Ed25519KeyPair::from_seed_unchecked(&seed).expect("seed has 32 bytes");
        Self {
            id: id.into(),
            seed,
            key,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn seed(&self) -> &[u8; 32] {
        &self.seed
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.key
            .public_key()
            .as_ref()
            .try_into()
            .expect("Ed25519 public keys have 32 bytes")
    }

    fn sign(&self, parts: &[&[u8]]) -> Vec<u8> {
        self.key.sign(&parts.concat()).as_ref().to_vec()
    }
}

/// Server side of `POST /pair-setup`, both transient (M1 to M4, with the
/// transient flag) and normal (M1 to M6, which stores the controller).
pub struct PairSetup {
    pin: String,
    step: SetupStep,
}

enum SetupStep {
    Idle,
    AwaitingProof { srp: srp::Server, transient: bool },
    AwaitingExchange { key: Vec<u8> },
    Done { secret: Option<Vec<u8>> },
}

impl PairSetup {
    /// AirPlay receivers without a configured password use the PIN "3939".
    pub fn new(pin: impl Into<String>) -> Self {
        Self {
            pin: pin.into(),
            step: SetupStep::Idle,
        }
    }

    /// Handles one request body and returns the response body. A normal
    /// pair-setup adds the controller to `controllers` at M5.
    pub fn handle(
        &mut self,
        request: &[u8],
        identity: &Identity,
        controllers: &mut Controllers,
    ) -> Result<Vec<u8>, Rejection> {
        let (state, result) = match parse(request) {
            Ok((state, tlv)) => (
                Some(state),
                self.advance(state, &tlv, identity, controllers),
            ),
            Err(e) => (None, Err(e)),
        };
        result.map_err(|error| {
            self.step = SetupStep::Idle;
            Rejection::new(error, state)
        })
    }

    pub fn is_complete(&self) -> bool {
        matches!(self.step, SetupStep::Done { .. })
    }

    /// The SRP session key after a transient pair-setup, which keys the
    /// connection's [`ChannelCipher`]s.
    pub fn session_secret(&self) -> Option<&[u8]> {
        match &self.step {
            SetupStep::Done { secret } => secret.as_deref(),
            _ => None,
        }
    }

    fn advance(
        &mut self,
        state: u8,
        tlv: &Tlv,
        identity: &Identity,
        controllers: &mut Controllers,
    ) -> Result<Vec<u8>, Error> {
        match (state, std::mem::replace(&mut self.step, SetupStep::Idle)) {
            (1, _) => self.start(tlv),
            (3, SetupStep::AwaitingProof { srp, transient }) => {
                self.prove(tlv, &srp, transient)
            }
            (5, SetupStep::AwaitingExchange { key }) => {
                self.exchange(tlv, &key, identity, controllers)
            }
            _ => Err(Error::UnexpectedState),
        }
    }

    fn start(&mut self, tlv: &Tlv) -> Result<Vec<u8>, Error> {
        if tlv.get(METHOD) != Some(&[METHOD_PAIR_SETUP]) {
            return Err(Error::Malformed);
        }
        // Flags are a little-endian integer, so the transient bit is in the
        // first byte.
        let transient = tlv
            .get(FLAGS)
            .and_then(<[u8]>::first)
            .is_some_and(|f| f & FLAG_TRANSIENT != 0);
        // A leading zero byte would make the salt hash differently in
        // implementations that treat it as a number.
        let mut salt: [u8; 16] = random();
        salt[0] |= 0x80;
        let secret: [u8; 32] = random();
        let srp = srp::Server::new(
            srp::Group::homekit(),
            SRP_USER,
            self.pin.as_bytes(),
            &salt,
            &secret,
        );
        let response = Tlv::new()
            .with(STATE, &[2])
            .with(SALT, &salt)
            .with(PUBLIC_KEY, srp.public_key())
            .encode();
        self.step = SetupStep::AwaitingProof { srp, transient };
        Ok(response)
    }

    fn prove(
        &mut self,
        tlv: &Tlv,
        srp: &srp::Server,
        transient: bool,
    ) -> Result<Vec<u8>, Error> {
        let a_pub = tlv.get(PUBLIC_KEY).ok_or(Error::Malformed)?;
        let proof = tlv.get(PROOF).ok_or(Error::Malformed)?;
        let session = srp.verify(a_pub, proof).ok_or(Error::Authentication)?;
        let response = Tlv::new()
            .with(STATE, &[4])
            .with(PROOF, &session.proof)
            .encode();
        self.step = if transient {
            SetupStep::Done {
                secret: Some(session.key),
            }
        } else {
            SetupStep::AwaitingExchange { key: session.key }
        };
        Ok(response)
    }

    fn exchange(
        &mut self,
        tlv: &Tlv,
        key: &[u8],
        identity: &Identity,
        controllers: &mut Controllers,
    ) -> Result<Vec<u8>, Error> {
        let encrypt_key =
            derive_key(key, "Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info");
        let mut data = tlv.get(ENCRYPTED_DATA).ok_or(Error::Malformed)?.to_vec();
        open(&encrypt_key, label_nonce(b"PS-Msg05"), &[], &mut data)?;
        let inner = Tlv::decode(&data)?;
        let id = identifier(&inner)?;
        let ltpk: [u8; 32] = inner
            .get(PUBLIC_KEY)
            .and_then(|k| k.try_into().ok())
            .ok_or(Error::Malformed)?;
        let signature = inner.get(SIGNATURE).ok_or(Error::Malformed)?;
        let x = derive_key(
            key,
            "Pair-Setup-Controller-Sign-Salt",
            "Pair-Setup-Controller-Sign-Info",
        );
        verify(&ltpk, &[&x, id.as_bytes(), &ltpk], signature)?;
        controllers.insert(id, ltpk);

        let x = derive_key(
            key,
            "Pair-Setup-Accessory-Sign-Salt",
            "Pair-Setup-Accessory-Sign-Info",
        );
        let ltpk = identity.public_key();
        let signature = identity.sign(&[&x, identity.id().as_bytes(), &ltpk]);
        let mut data = Tlv::new()
            .with(IDENTIFIER, identity.id().as_bytes())
            .with(PUBLIC_KEY, &ltpk)
            .with(SIGNATURE, &signature)
            .encode();
        seal(&encrypt_key, label_nonce(b"PS-Msg06"), &[], &mut data);
        self.step = SetupStep::Done { secret: None };
        Ok(Tlv::new()
            .with(STATE, &[6])
            .with(ENCRYPTED_DATA, &data)
            .encode())
    }
}

/// Server side of `POST /pair-verify` (M1 to M4).
pub struct PairVerify {
    step: VerifyStep,
}

enum VerifyStep {
    Idle,
    AwaitingFinish {
        shared: [u8; 32],
        controller_key: [u8; 32],
        receiver_key: [u8; 32],
    },
    Done {
        shared: [u8; 32],
        controller: String,
    },
}

impl Default for PairVerify {
    fn default() -> Self {
        Self::new()
    }
}

impl PairVerify {
    pub fn new() -> Self {
        Self {
            step: VerifyStep::Idle,
        }
    }

    /// Handles one request body and returns the response body. With
    /// `controllers` set to `None`, any controller is accepted without a
    /// check of its signature, as receivers without HomeKit access control
    /// do.
    pub fn handle(
        &mut self,
        request: &[u8],
        identity: &Identity,
        controllers: Option<&Controllers>,
    ) -> Result<Vec<u8>, Rejection> {
        let (state, result) = match parse(request) {
            Ok((state, tlv)) => (
                Some(state),
                self.advance(state, &tlv, identity, controllers),
            ),
            Err(e) => (None, Err(e)),
        };
        result.map_err(|error| {
            self.step = VerifyStep::Idle;
            Rejection::new(error, state)
        })
    }

    /// The X25519 shared secret, which keys the connection's
    /// [`ChannelCipher`]s.
    pub fn shared_secret(&self) -> Option<&[u8]> {
        match &self.step {
            VerifyStep::Done { shared, .. } => Some(shared),
            _ => None,
        }
    }

    pub fn controller_id(&self) -> Option<&str> {
        match &self.step {
            VerifyStep::Done { controller, .. } => Some(controller),
            _ => None,
        }
    }

    fn advance(
        &mut self,
        state: u8,
        tlv: &Tlv,
        identity: &Identity,
        controllers: Option<&Controllers>,
    ) -> Result<Vec<u8>, Error> {
        match (state, std::mem::replace(&mut self.step, VerifyStep::Idle)) {
            (1, _) => self.start(tlv, identity),
            (
                3,
                VerifyStep::AwaitingFinish {
                    shared,
                    controller_key,
                    receiver_key,
                },
            ) => self.finish(tlv, shared, &controller_key, &receiver_key, controllers),
            _ => Err(Error::UnexpectedState),
        }
    }

    fn start(&mut self, tlv: &Tlv, identity: &Identity) -> Result<Vec<u8>, Error> {
        let controller_key: [u8; 32] = tlv
            .get(PUBLIC_KEY)
            .and_then(|k| k.try_into().ok())
            .ok_or(Error::Malformed)?;
        let rng = SystemRandom::new();
        let private =
            EphemeralPrivateKey::generate(&X25519, &rng).expect("system random");
        let receiver_key: [u8; 32] = private
            .compute_public_key()
            .expect("X25519 public key")
            .as_ref()
            .try_into()
            .expect("X25519 public keys have 32 bytes");
        let peer = UnparsedPublicKey::new(&X25519, controller_key);
        let shared = agreement::agree_ephemeral(private, &peer, |s| {
            <[u8; 32]>::try_from(s).expect("X25519 secrets have 32 bytes")
        })
        .map_err(|_| Error::Authentication)?;

        let signature =
            identity.sign(&[&receiver_key, identity.id().as_bytes(), &controller_key]);
        let mut data = Tlv::new()
            .with(IDENTIFIER, identity.id().as_bytes())
            .with(SIGNATURE, &signature)
            .encode();
        let key = derive_key(
            &shared,
            "Pair-Verify-Encrypt-Salt",
            "Pair-Verify-Encrypt-Info",
        );
        seal(&key, label_nonce(b"PV-Msg02"), &[], &mut data);
        self.step = VerifyStep::AwaitingFinish {
            shared,
            controller_key,
            receiver_key,
        };
        Ok(Tlv::new()
            .with(STATE, &[2])
            .with(PUBLIC_KEY, &receiver_key)
            .with(ENCRYPTED_DATA, &data)
            .encode())
    }

    fn finish(
        &mut self,
        tlv: &Tlv,
        shared: [u8; 32],
        controller_key: &[u8; 32],
        receiver_key: &[u8; 32],
        controllers: Option<&Controllers>,
    ) -> Result<Vec<u8>, Error> {
        let key = derive_key(
            &shared,
            "Pair-Verify-Encrypt-Salt",
            "Pair-Verify-Encrypt-Info",
        );
        let mut data = tlv.get(ENCRYPTED_DATA).ok_or(Error::Malformed)?.to_vec();
        open(&key, label_nonce(b"PV-Msg03"), &[], &mut data)?;
        let inner = Tlv::decode(&data)?;
        let id = identifier(&inner)?;
        let signature = inner.get(SIGNATURE).ok_or(Error::Malformed)?;
        if let Some(controllers) = controllers {
            let ltpk = controllers.get(&id).ok_or(Error::UnknownController)?;
            verify(
                ltpk,
                &[controller_key, id.as_bytes(), receiver_key],
                signature,
            )?;
        }
        self.step = VerifyStep::Done {
            shared,
            controller: id,
        };
        Ok(Tlv::new().with(STATE, &[4]).encode())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// The RTSP connection that carried the pairing.
    Control,
    /// The connection the receiver opens back to the controller.
    Events,
}

/// Frames a connection after pairing: a 2-byte little-endian plaintext
/// length (at most 1024), which is also the AAD, then ChaCha20-Poly1305
/// ciphertext and tag. Each direction has its own key and counter nonce.
pub struct ChannelCipher {
    seal: LessSafeKey,
    open: LessSafeKey,
    seal_count: u64,
    open_count: u64,
}

impl ChannelCipher {
    /// The receiver's side of `channel`.
    pub fn receiver(channel: Channel, secret: &[u8]) -> Self {
        match channel {
            Channel::Control => Self::new(
                secret,
                "Control-Salt",
                "Control-Read-Encryption-Key",
                "Control-Write-Encryption-Key",
            ),
            Channel::Events => Self::new(
                secret,
                "Events-Salt",
                "Events-Write-Encryption-Key",
                "Events-Read-Encryption-Key",
            ),
        }
    }

    /// The controller's side of `channel`.
    pub fn controller(channel: Channel, secret: &[u8]) -> Self {
        let mut cipher = Self::receiver(channel, secret);
        std::mem::swap(&mut cipher.seal, &mut cipher.open);
        cipher
    }

    fn new(secret: &[u8], salt: &str, seal_info: &str, open_info: &str) -> Self {
        Self {
            seal: aead_key(&derive_key(secret, salt, seal_info)),
            open: aead_key(&derive_key(secret, salt, open_info)),
            seal_count: 0,
            open_count: 0,
        }
    }

    pub fn encrypt(&mut self, plaintext: &[u8]) -> Vec<u8> {
        let frames = plaintext.len().div_ceil(MAX_FRAME);
        let mut out = Vec::with_capacity(plaintext.len() + frames * (2 + TAG_LEN));
        for chunk in plaintext.chunks(MAX_FRAME) {
            let len = (chunk.len() as u16).to_le_bytes();
            let mut frame = chunk.to_vec();
            self.seal
                .seal_in_place_append_tag(
                    counter_nonce(self.seal_count),
                    Aad::from(len),
                    &mut frame,
                )
                .expect("frame fits ChaCha20-Poly1305");
            self.seal_count += 1;
            out.extend_from_slice(&len);
            out.extend_from_slice(&frame);
        }
        out
    }

    /// Decrypts and removes every complete frame at the front of `buf`.
    /// Returns `None` when `buf` holds no complete frame yet.
    pub fn decrypt(&mut self, buf: &mut Vec<u8>) -> Result<Option<Vec<u8>>, Error> {
        let mut out = None;
        while let [lo, hi, ..] = buf[..] {
            let len = usize::from(u16::from_le_bytes([lo, hi]));
            if len > MAX_FRAME {
                return Err(Error::Malformed);
            }
            let Some(sealed) = buf.get(2..2 + len + TAG_LEN) else {
                break;
            };
            let mut frame = sealed.to_vec();
            let plain = self
                .open
                .open_in_place(
                    counter_nonce(self.open_count),
                    Aad::from([lo, hi]),
                    &mut frame,
                )
                .map_err(|_| Error::Authentication)?;
            self.open_count += 1;
            out.get_or_insert_with(Vec::new).extend_from_slice(plain);
            buf.drain(..2 + len + TAG_LEN);
        }
        Ok(out)
    }
}

fn parse(request: &[u8]) -> Result<(u8, Tlv), Error> {
    let tlv = Tlv::decode(request)?;
    match tlv.get(STATE) {
        Some(&[state]) => Ok((state, tlv)),
        _ => Err(Error::Malformed),
    }
}

fn identifier(tlv: &Tlv) -> Result<String, Error> {
    let id = tlv.get(IDENTIFIER).ok_or(Error::Malformed)?;
    String::from_utf8(id.to_vec()).map_err(|_| Error::Malformed)
}

fn verify(public_key: &[u8; 32], parts: &[&[u8]], signature: &[u8]) -> Result<(), Error> {
    ring::signature::UnparsedPublicKey::new(&ED25519, public_key)
        .verify(&parts.concat(), signature)
        .map_err(|_| Error::Authentication)
}

fn random<const N: usize>() -> [u8; N] {
    let mut out = [0; N];
    SystemRandom::new()
        .fill(&mut out)
        .expect("system random generator failed");
    out
}

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn hkdf(
    algorithm: hkdf::Algorithm,
    ikm: &[u8],
    salt: &[u8],
    info: &[u8],
    out: &mut [u8],
) {
    hkdf::Salt::new(algorithm, salt)
        .extract(ikm)
        .expand(&[info], Len(out.len()))
        .and_then(|okm| okm.fill(out))
        .expect("HKDF output fits the hash");
}

fn derive_key(secret: &[u8], salt: &str, info: &str) -> [u8; 32] {
    let mut key = [0; 32];
    hkdf(
        hkdf::HKDF_SHA512,
        secret,
        salt.as_bytes(),
        info.as_bytes(),
        &mut key,
    );
    key
}

fn aead_key(key: &[u8; 32]) -> LessSafeKey {
    LessSafeKey::new(UnboundKey::new(&aead::CHACHA20_POLY1305, key).expect("32-byte key"))
}

/// Nonces are 12 bytes: four zero bytes, then eight bytes of label or
/// little-endian counter.
fn label_nonce(label: &[u8; 8]) -> Nonce {
    let mut nonce = [0; 12];
    nonce[4..].copy_from_slice(label);
    Nonce::assume_unique_for_key(nonce)
}

fn counter_nonce(counter: u64) -> Nonce {
    label_nonce(&counter.to_le_bytes())
}

fn seal(key: &[u8; 32], nonce: Nonce, aad: &[u8], data: &mut Vec<u8>) {
    aead_key(key)
        .seal_in_place_append_tag(nonce, Aad::from(aad), data)
        .expect("message fits ChaCha20-Poly1305");
}

fn open(
    key: &[u8; 32],
    nonce: Nonce,
    aad: &[u8],
    data: &mut Vec<u8>,
) -> Result<(), Error> {
    let len = aead_key(key)
        .open_in_place(nonce, Aad::from(aad), data)
        .map_err(|_| Error::Authentication)?
        .len();
    data.truncate(len);
    Ok(())
}

/// The sender side of transient pair-setup (PIN 3939), for test senders.
pub struct TransientClient {
    srp: srp::Client,
    key: Vec<u8>,
    expected_proof: Vec<u8>,
}

impl Default for TransientClient {
    fn default() -> Self {
        Self::new()
    }
}

impl TransientClient {
    pub fn new() -> Self {
        Self {
            srp: srp::Client::new(
                srp::Group::homekit(),
                SRP_USER,
                b"3939",
                &random::<32>(),
            ),
            key: Vec::new(),
            expected_proof: Vec::new(),
        }
    }

    pub fn m1(&self) -> Vec<u8> {
        Tlv::new()
            .with(STATE, &[1])
            .with(METHOD, &[0])
            .with(FLAGS, &[FLAG_TRANSIENT])
            .encode()
    }

    pub fn m3(&mut self, m2: &[u8]) -> Result<Vec<u8>, Error> {
        let m2 = Tlv::decode(m2)?;
        if m2.get(STATE) != Some(&[2][..]) {
            return Err(Error::UnexpectedState);
        }
        let salt = m2.get(SALT).ok_or(Error::Malformed)?;
        let public = m2.get(PUBLIC_KEY).ok_or(Error::Malformed)?;
        let session = self
            .srp
            .session(salt, public)
            .ok_or(Error::Authentication)?;
        self.key = session.key;
        self.expected_proof = session.expected_server_proof;
        Ok(Tlv::new()
            .with(STATE, &[3])
            .with(PUBLIC_KEY, self.srp.public_key())
            .with(PROOF, &session.proof)
            .encode())
    }

    /// Checks the receiver's proof and returns the session secret.
    pub fn finish(&self, m4: &[u8]) -> Result<&[u8], Error> {
        let m4 = Tlv::decode(m4)?;
        if m4.get(STATE) != Some(&[4][..]) {
            return Err(Error::UnexpectedState);
        }
        if m4.get(PROOF) != Some(&self.expected_proof[..]) {
            return Err(Error::Authentication);
        }
        Ok(&self.key)
    }
}

#[cfg(test)]
mod tests {
    use super::srp::decode_hex;
    use super::*;

    const PIN: &str = "3939";

    fn identity() -> Identity {
        Identity::from_seed("AA:BB:CC:DD:EE:FF", [0x42; 32])
    }

    fn state_of(body: &[u8]) -> u8 {
        Tlv::decode(body).unwrap().get(STATE).unwrap()[0]
    }

    /// Controller side of pair-setup, as an iOS device runs it.
    struct SetupClient {
        srp: srp::Client,
        key: Vec<u8>,
        expected_proof: Vec<u8>,
    }

    impl SetupClient {
        fn new(password: &str) -> Self {
            Self {
                srp: srp::Client::new(
                    srp::Group::homekit(),
                    SRP_USER,
                    password.as_bytes(),
                    &random::<32>(),
                ),
                key: Vec::new(),
                expected_proof: Vec::new(),
            }
        }

        fn m1(transient: bool) -> Vec<u8> {
            let tlv = Tlv::new().with(STATE, &[1]).with(METHOD, &[0]);
            if transient {
                tlv.with(FLAGS, &[FLAG_TRANSIENT]).encode()
            } else {
                tlv.encode()
            }
        }

        fn m3(&mut self, m2: &[u8]) -> Vec<u8> {
            let m2 = Tlv::decode(m2).unwrap();
            assert_eq!(m2.get(STATE), Some(&[2][..]));
            let salt = m2.get(SALT).unwrap();
            let session = self.srp.session(salt, m2.get(PUBLIC_KEY).unwrap()).unwrap();
            self.key = session.key;
            self.expected_proof = session.expected_server_proof;
            Tlv::new()
                .with(STATE, &[3])
                .with(PUBLIC_KEY, self.srp.public_key())
                .with(PROOF, &session.proof)
                .encode()
        }

        fn check_m4(&self, m4: &[u8]) {
            let m4 = Tlv::decode(m4).unwrap();
            assert_eq!(m4.get(STATE), Some(&[4][..]));
            assert_eq!(m4.get(PROOF), Some(&self.expected_proof[..]));
        }

        fn m5(&self, controller: &Identity) -> Vec<u8> {
            let x = derive_key(
                &self.key,
                "Pair-Setup-Controller-Sign-Salt",
                "Pair-Setup-Controller-Sign-Info",
            );
            let ltpk = controller.public_key();
            let signature = controller.sign(&[&x, controller.id().as_bytes(), &ltpk]);
            let mut data = Tlv::new()
                .with(IDENTIFIER, controller.id().as_bytes())
                .with(PUBLIC_KEY, &ltpk)
                .with(SIGNATURE, &signature)
                .encode();
            seal(
                &self.encrypt_key(),
                label_nonce(b"PS-Msg05"),
                &[],
                &mut data,
            );
            Tlv::new()
                .with(STATE, &[5])
                .with(ENCRYPTED_DATA, &data)
                .encode()
        }

        /// Returns the receiver's identifier and long-term public key.
        fn check_m6(&self, m6: &[u8]) -> (String, [u8; 32]) {
            let m6 = Tlv::decode(m6).unwrap();
            assert_eq!(m6.get(STATE), Some(&[6][..]));
            let mut data = m6.get(ENCRYPTED_DATA).unwrap().to_vec();
            open(
                &self.encrypt_key(),
                label_nonce(b"PS-Msg06"),
                &[],
                &mut data,
            )
            .unwrap();
            let inner = Tlv::decode(&data).unwrap();
            let id = identifier(&inner).unwrap();
            let ltpk: [u8; 32] = inner.get(PUBLIC_KEY).unwrap().try_into().unwrap();
            let x = derive_key(
                &self.key,
                "Pair-Setup-Accessory-Sign-Salt",
                "Pair-Setup-Accessory-Sign-Info",
            );
            verify(
                &ltpk,
                &[&x, id.as_bytes(), &ltpk],
                inner.get(SIGNATURE).unwrap(),
            )
            .unwrap();
            (id, ltpk)
        }

        fn encrypt_key(&self) -> [u8; 32] {
            derive_key(
                &self.key,
                "Pair-Setup-Encrypt-Salt",
                "Pair-Setup-Encrypt-Info",
            )
        }
    }

    /// Controller side of pair-verify.
    struct VerifyClient {
        private: Option<EphemeralPrivateKey>,
        public: [u8; 32],
        shared: [u8; 32],
    }

    impl VerifyClient {
        fn new() -> Self {
            let private =
                EphemeralPrivateKey::generate(&X25519, &SystemRandom::new()).unwrap();
            let public = private
                .compute_public_key()
                .unwrap()
                .as_ref()
                .try_into()
                .unwrap();
            Self {
                private: Some(private),
                public,
                shared: [0; 32],
            }
        }

        fn m1(&self) -> Vec<u8> {
            Tlv::new()
                .with(STATE, &[1])
                .with(PUBLIC_KEY, &self.public)
                .encode()
        }

        fn m3(
            &mut self,
            m2: &[u8],
            controller: &Identity,
            receiver: &Identity,
        ) -> Vec<u8> {
            let m2 = Tlv::decode(m2).unwrap();
            assert_eq!(m2.get(STATE), Some(&[2][..]));
            let receiver_key: [u8; 32] = m2.get(PUBLIC_KEY).unwrap().try_into().unwrap();
            let peer = UnparsedPublicKey::new(&X25519, receiver_key);
            self.shared =
                agreement::agree_ephemeral(self.private.take().unwrap(), &peer, |s| {
                    <[u8; 32]>::try_from(s).unwrap()
                })
                .unwrap();
            let key = derive_key(
                &self.shared,
                "Pair-Verify-Encrypt-Salt",
                "Pair-Verify-Encrypt-Info",
            );

            let mut data = m2.get(ENCRYPTED_DATA).unwrap().to_vec();
            open(&key, label_nonce(b"PV-Msg02"), &[], &mut data).unwrap();
            let inner = Tlv::decode(&data).unwrap();
            let id = identifier(&inner).unwrap();
            assert_eq!(id, receiver.id());
            let signed: &[&[u8]] = &[&receiver_key, id.as_bytes(), &self.public];
            verify(
                &receiver.public_key(),
                signed,
                inner.get(SIGNATURE).unwrap(),
            )
            .unwrap();

            let signature = controller.sign(&[
                &self.public,
                controller.id().as_bytes(),
                &receiver_key,
            ]);
            let mut data = Tlv::new()
                .with(IDENTIFIER, controller.id().as_bytes())
                .with(SIGNATURE, &signature)
                .encode();
            seal(&key, label_nonce(b"PV-Msg03"), &[], &mut data);
            Tlv::new()
                .with(STATE, &[3])
                .with(ENCRYPTED_DATA, &data)
                .encode()
        }
    }

    fn transient_setup() -> (PairSetup, SetupClient) {
        let receiver = identity();
        let mut controllers = Controllers::new();
        let mut setup = PairSetup::new(PIN);
        let mut client = SetupClient::new(PIN);
        let m2 = setup
            .handle(&SetupClient::m1(true), &receiver, &mut controllers)
            .unwrap();
        let m4 = setup
            .handle(&client.m3(&m2), &receiver, &mut controllers)
            .unwrap();
        client.check_m4(&m4);
        assert!(controllers.is_empty());
        (setup, client)
    }

    #[test]
    fn transient_pair_setup() {
        let (setup, client) = transient_setup();
        assert!(setup.is_complete());
        assert_eq!(setup.session_secret(), Some(&client.key[..]));
        assert_eq!(client.key.len(), 64);
    }

    #[test]
    fn channel_round_trip() {
        let (setup, client) = transient_setup();
        let mut receiver =
            ChannelCipher::receiver(Channel::Control, setup.session_secret().unwrap());
        let mut controller = ChannelCipher::controller(Channel::Control, &client.key);

        let request = b"SETUP rtsp://10.0.0.2/1 RTSP/1.0\r\nCSeq: 3\r\n\r\n".to_vec();
        let long: Vec<u8> = (0..2500u32).map(|i| i as u8).collect();
        let mut wire = controller.encrypt(&request);
        wire.extend(controller.encrypt(&long));
        assert_eq!(wire.len(), request.len() + long.len() + 4 * 18);

        let mut buf = Vec::new();
        let mut received = Vec::new();
        for byte in &wire {
            buf.push(*byte);
            if let Some(plain) = receiver.decrypt(&mut buf).unwrap() {
                received.extend(plain);
            }
        }
        assert!(buf.is_empty());
        assert_eq!(received, [request, long].concat());

        let mut buf = receiver.encrypt(b"RTSP/1.0 200 OK\r\n\r\n");
        let second = receiver.encrypt(b"second");
        buf.extend_from_slice(&second[..5]);
        assert_eq!(
            controller.decrypt(&mut buf).unwrap().as_deref(),
            Some(&b"RTSP/1.0 200 OK\r\n\r\n"[..])
        );
        assert_eq!(controller.decrypt(&mut buf).unwrap(), None);
        buf.extend_from_slice(&second[5..]);
        assert_eq!(
            controller.decrypt(&mut buf).unwrap().as_deref(),
            Some(&b"second"[..])
        );
        assert!(receiver.encrypt(&[]).is_empty());
    }

    /// The receiver writes control frames with the controller's read key and
    /// event frames with the events write key.
    #[test]
    fn channel_key_directions() {
        let secret = [7u8; 32];
        let check = |channel, salt: &str, info: &str| {
            let mut frame = ChannelCipher::receiver(channel, &secret).encrypt(b"hello");
            let key = derive_key(&secret, salt, info);
            let len = [frame[0], frame[1]];
            let mut sealed = frame.split_off(2);
            open(&key, counter_nonce(0), &len, &mut sealed).unwrap();
            assert_eq!(sealed, b"hello");
        };
        check(
            Channel::Control,
            "Control-Salt",
            "Control-Read-Encryption-Key",
        );
        check(
            Channel::Events,
            "Events-Salt",
            "Events-Write-Encryption-Key",
        );
    }

    #[test]
    fn channel_rejects_bad_frames() {
        let secret = [9u8; 64];
        let mut controller = ChannelCipher::controller(Channel::Control, &secret);
        let mut wire = controller.encrypt(b"payload");
        wire[4] ^= 1;
        let mut receiver = ChannelCipher::receiver(Channel::Control, &secret);
        assert_eq!(receiver.decrypt(&mut wire), Err(Error::Authentication));

        let mut oversized = vec![0x01, 0x04];
        oversized.resize(2 + 1025 + TAG_LEN, 0);
        let mut receiver = ChannelCipher::receiver(Channel::Control, &secret);
        assert_eq!(receiver.decrypt(&mut oversized), Err(Error::Malformed));

        let mut controller = ChannelCipher::controller(Channel::Control, &secret);
        let _first = controller.encrypt(b"one");
        let mut second = controller.encrypt(b"two");
        let mut receiver = ChannelCipher::receiver(Channel::Control, &secret);
        assert_eq!(receiver.decrypt(&mut second), Err(Error::Authentication));

        let mut wrong_direction =
            ChannelCipher::receiver(Channel::Control, &secret).encrypt(b"x");
        let mut receiver = ChannelCipher::receiver(Channel::Control, &secret);
        assert_eq!(
            receiver.decrypt(&mut wrong_direction),
            Err(Error::Authentication)
        );
    }

    #[test]
    fn homekit_pair_setup_then_verify() {
        let receiver = identity();
        let controller =
            Identity::from_seed("8E1B2B1C-1D52-4F3E-9C6A-1234567890AB", [0x17; 32]);
        let mut controllers = Controllers::new();

        let mut setup = PairSetup::new(PIN);
        let mut client = SetupClient::new(PIN);
        let m2 = setup
            .handle(&SetupClient::m1(false), &receiver, &mut controllers)
            .unwrap();
        let m4 = setup
            .handle(&client.m3(&m2), &receiver, &mut controllers)
            .unwrap();
        client.check_m4(&m4);
        assert!(!setup.is_complete());
        let m6 = setup
            .handle(&client.m5(&controller), &receiver, &mut controllers)
            .unwrap();
        assert_eq!(
            client.check_m6(&m6),
            (receiver.id().to_owned(), receiver.public_key())
        );
        assert!(setup.is_complete());
        assert_eq!(setup.session_secret(), None);
        assert_eq!(
            controllers.get(controller.id()),
            Some(&controller.public_key())
        );

        let mut verify = PairVerify::new();
        let mut client = VerifyClient::new();
        let m2 = verify
            .handle(&client.m1(), &receiver, Some(&controllers))
            .unwrap();
        let m3 = client.m3(&m2, &controller, &receiver);
        let m4 = verify.handle(&m3, &receiver, Some(&controllers)).unwrap();
        assert_eq!(Tlv::decode(&m4).unwrap(), Tlv::new().with(STATE, &[4]));
        assert_eq!(verify.shared_secret(), Some(&client.shared[..]));
        assert_eq!(verify.controller_id(), Some(controller.id()));

        let mut ours =
            ChannelCipher::receiver(Channel::Events, verify.shared_secret().unwrap());
        let mut theirs = ChannelCipher::controller(Channel::Events, &client.shared);
        let mut wire = ours.encrypt(b"POST /command RTSP/1.0\r\n\r\n");
        assert_eq!(
            theirs.decrypt(&mut wire).unwrap().as_deref(),
            Some(&b"POST /command RTSP/1.0\r\n\r\n"[..])
        );
    }

    #[test]
    fn verify_checks_controllers() {
        let receiver = identity();
        let controller = Identity::from_seed("stranger", [0x33; 32]);
        let run = |controllers: Option<&Controllers>| {
            let mut verify = PairVerify::new();
            let mut client = VerifyClient::new();
            let m2 = verify.handle(&client.m1(), &receiver, controllers).unwrap();
            let m3 = client.m3(&m2, &controller, &receiver);
            verify.handle(&m3, &receiver, controllers)
        };

        let rejection = run(Some(&Controllers::new())).unwrap_err();
        assert_eq!(rejection.error, Error::UnknownController);
        let response = Tlv::decode(&rejection.response).unwrap();
        assert_eq!(response.get(STATE), Some(&[4][..]));
        assert_eq!(response.get(ERROR), Some(&[ERROR_AUTHENTICATION][..]));

        let impostor =
            Controllers::from([(controller.id().to_owned(), identity().public_key())]);
        assert_eq!(
            run(Some(&impostor)).unwrap_err().error,
            Error::Authentication
        );
        assert!(run(None).is_ok());
    }

    #[test]
    fn setup_rejects_bad_requests() {
        let receiver = identity();
        let mut controllers = Controllers::new();
        let mut setup = PairSetup::new(PIN);
        let mut error = |body: &[u8]| {
            let mut setup = PairSetup::new(PIN);
            setup
                .handle(body, &receiver, &mut controllers)
                .unwrap_err()
                .error
        };

        assert_eq!(error(&[STATE, 1]), Error::Malformed);
        assert_eq!(error(&[]), Error::Malformed);
        assert_eq!(
            error(&Tlv::new().with(STATE, &[1]).encode()),
            Error::Malformed
        );
        assert_eq!(
            error(&Tlv::new().with(STATE, &[1, 0]).encode()),
            Error::Malformed
        );
        assert_eq!(
            error(&Tlv::new().with(STATE, &[3]).encode()),
            Error::UnexpectedState
        );
        assert_eq!(
            error(&Tlv::new().with(STATE, &[9]).encode()),
            Error::UnexpectedState
        );

        let mut client = SetupClient::new("0000");
        let m2 = setup
            .handle(&SetupClient::m1(true), &receiver, &mut controllers)
            .unwrap();
        let rejection = setup
            .handle(&client.m3(&m2), &receiver, &mut controllers)
            .unwrap_err();
        assert_eq!(rejection.error, Error::Authentication);
        assert_eq!(state_of(&rejection.response), 4);
        assert_eq!(
            Tlv::decode(&rejection.response).unwrap().get(ERROR),
            Some(&[ERROR_AUTHENTICATION][..])
        );
        assert!(!setup.is_complete());
        assert_eq!(setup.session_secret(), None);

        let mut client = SetupClient::new(PIN);
        let m2 = setup
            .handle(&SetupClient::m1(false), &receiver, &mut controllers)
            .unwrap();
        setup
            .handle(&client.m3(&m2), &receiver, &mut controllers)
            .unwrap();
        let forged = Tlv::new()
            .with(STATE, &[5])
            .with(ENCRYPTED_DATA, &[0; 80])
            .encode();
        let rejection = setup
            .handle(&forged, &receiver, &mut controllers)
            .unwrap_err();
        assert_eq!(rejection.error, Error::Authentication);
        assert_eq!(state_of(&rejection.response), 6);
        assert!(controllers.is_empty());
    }

    /// Every prefix of M3 and M5 is refused, also when it is still valid
    /// TLV8 and reaches the state machine at the right step.
    #[test]
    fn truncated_messages_are_refused() {
        let receiver = identity();
        let controller = Identity::from_seed("controller", [0x55; 32]);
        let mut controllers = Controllers::new();
        let mut setup = PairSetup::new(PIN);
        let mut client = SetupClient::new(PIN);
        let m2 = setup
            .handle(&SetupClient::m1(false), &receiver, &mut controllers)
            .unwrap();
        let m3 = client.m3(&m2);
        let at_m3 = setup;

        for len in 0..m3.len() {
            let mut setup = PairSetup::new(PIN);
            if Tlv::decode(&m3[..len]).is_ok() {
                setup.step = SetupStep::AwaitingProof {
                    srp: srp::Server::new(
                        srp::Group::homekit(),
                        SRP_USER,
                        PIN.as_bytes(),
                        &[1; 16],
                        &[2; 32],
                    ),
                    transient: false,
                };
            }
            assert!(
                setup
                    .handle(&m3[..len], &receiver, &mut controllers)
                    .is_err()
            );
        }

        let mut setup = at_m3;
        client.check_m4(&setup.handle(&m3, &receiver, &mut controllers).unwrap());
        let m5 = client.m5(&controller);
        for len in 0..m5.len() {
            let mut setup = PairSetup::new(PIN);
            setup.step = SetupStep::AwaitingExchange {
                key: client.key.clone(),
            };
            assert!(
                setup
                    .handle(&m5[..len], &receiver, &mut controllers)
                    .is_err()
            );
        }
        assert!(controllers.is_empty());
        assert!(setup.handle(&m5, &receiver, &mut controllers).is_ok());

        let mut client = VerifyClient::new();
        let m1 = client.m1();
        for len in 0..m1.len() {
            assert!(
                PairVerify::new()
                    .handle(&m1[..len], &receiver, None)
                    .is_err()
            );
        }
        let mut verify = PairVerify::new();
        let m3 = client.m3(
            &verify.handle(&m1, &receiver, None).unwrap(),
            &controller,
            &receiver,
        );
        let VerifyStep::AwaitingFinish {
            shared,
            controller_key,
            receiver_key,
        } = verify.step
        else {
            panic!("pair-verify did not reach M3");
        };
        for len in 0..m3.len() {
            let mut verify = PairVerify::new();
            verify.step = VerifyStep::AwaitingFinish {
                shared,
                controller_key,
                receiver_key,
            };
            assert!(verify.handle(&m3[..len], &receiver, None).is_err());
        }
    }

    #[test]
    fn verify_rejects_out_of_order() {
        let receiver = identity();
        let mut verify = PairVerify::new();
        let m3 = Tlv::new()
            .with(STATE, &[3])
            .with(ENCRYPTED_DATA, &[0; 40])
            .encode();
        let rejection = verify.handle(&m3, &receiver, None).unwrap_err();
        assert_eq!(rejection.error, Error::UnexpectedState);
        assert_eq!(state_of(&rejection.response), 4);

        let short_key = Tlv::new()
            .with(STATE, &[1])
            .with(PUBLIC_KEY, &[1; 31])
            .encode();
        assert_eq!(
            verify
                .handle(&short_key, &receiver, None)
                .unwrap_err()
                .error,
            Error::Malformed
        );
        let zero_key = Tlv::new()
            .with(STATE, &[1])
            .with(PUBLIC_KEY, &[0; 32])
            .encode();
        assert_eq!(
            verify.handle(&zero_key, &receiver, None).unwrap_err().error,
            Error::Authentication
        );
        assert_eq!(verify.shared_secret(), None);
    }

    /// RFC 5869 test case 1, through the same wrapper as the SHA-512 keys.
    #[test]
    fn hkdf_rfc5869() {
        let mut okm = [0; 42];
        hkdf(
            hkdf::HKDF_SHA256,
            &[0x0b; 22],
            &decode_hex("000102030405060708090a0b0c"),
            &decode_hex("f0f1f2f3f4f5f6f7f8f9"),
            &mut okm,
        );
        assert_eq!(
            okm[..],
            decode_hex(
                "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865"
            )
        );
    }

    /// RFC 8439 section 2.8.2.
    #[test]
    fn chacha20_poly1305_rfc8439() {
        let key: [u8; 32] = decode_hex(
            "808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f",
        )
        .try_into()
        .unwrap();
        let nonce = || {
            Nonce::try_assume_unique_for_key(&decode_hex("070000004041424344454647"))
                .unwrap()
        };
        let aad = decode_hex("50515253c0c1c2c3c4c5c6c7");
        let plaintext =
            b"Ladies and Gentlemen of the class of '99: If I could offer you only one \
            tip for the future, sunscreen would be it.";
        let mut data = plaintext.to_vec();
        seal(&key, nonce(), &aad, &mut data);
        let expected = decode_hex(
            "d31a8d34648e60db7b86afbc53ef7ec2a4aded51296e08fea9e2b5a736ee62d6
             3dbea45e8ca9671282fafb69da92728b1a71de0a9e060b2905d6a5b67ecd3b36
             92ddbd7f2d778b8c9803aee328091b58fab324e4fad675945585808b4831d7bc
             3ff4def08e4b7a9de576d26586cec64b6116
             1ae10b594f09e26a7e902ecbd0600691",
        );
        assert_eq!(data, expected);
        open(&key, nonce(), &aad, &mut data).unwrap();
        assert_eq!(data, plaintext);
        let mut tampered = expected.clone();
        tampered[0] ^= 1;
        assert_eq!(
            open(&key, nonce(), &aad, &mut tampered),
            Err(Error::Authentication)
        );
    }

    /// RFC 8032 section 7.1, test 1.
    #[test]
    fn ed25519_rfc8032() {
        let seed = decode_hex(
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
        );
        let identity = Identity::from_seed("id", seed.try_into().unwrap());
        assert_eq!(
            identity.public_key()[..],
            decode_hex(
                "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
            )
        );
        assert_eq!(
            identity.sign(&[]),
            decode_hex(
                "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
            )
        );
        assert_eq!(
            Identity::from_seed("id", *identity.seed()).public_key(),
            identity.public_key()
        );
    }
}

//! SRP-6a (RFC 5054) with the conventions of HomeKit pair-setup.
//!
//! Numbers are hashed in their shortest big-endian form, except where RFC 5054
//! pads them to the length of N (`k` and `u`). The session key is `H(S)`.

use crypto_bigint::BoxedUint;
use crypto_bigint::modular::{BoxedMontyForm, BoxedMontyParams};
use ring::digest;

const N_3072: &str = "
    FFFFFFFF FFFFFFFF C90FDAA2 2168C234 C4C6628B 80DC1CD1 29024E08
    8A67CC74 020BBEA6 3B139B22 514A0879 8E3404DD EF9519B3 CD3A431B
    302B0A6D F25F1437 4FE1356D 6D51C245 E485B576 625E7EC6 F44C42E9
    A637ED6B 0BFF5CB6 F406B7ED EE386BFB 5A899FA5 AE9F2411 7C4B1FE6
    49286651 ECE45B3D C2007CB8 A163BF05 98DA4836 1C55D39A 69163FA8
    FD24CF5F 83655D23 DCA3AD96 1C62F356 208552BB 9ED52907 7096966D
    670C354E 4ABC9804 F1746C08 CA18217C 32905E46 2E36CE3B E39E772C
    180E8603 9B2783A2 EC07A28F B5C55DF0 6F4C52C9 DE2BCBF6 95581718
    3995497C EA956AE5 15D22618 98FA0510 15728E5A 8AAAC42D AD33170D
    04507A33 A85521AB DF1CBA64 ECFB8504 58DBEF0A 8AEA7157 5D060C7D
    B3970F85 A6E1E4C7 ABF5AE8C DB0933D7 1E8C94E0 4A25619D CEE3D226
    1AD2EE6B F12FFA06 D98A0864 D8760273 3EC86A64 521F2B18 177B200C
    BBE11757 7A615D6C 770988C0 BAD946E2 08E24FA0 74E5AB31 43DB5BFC
    E0FD108E 4B82D120 A93AD2CA FFFFFFFF FFFFFFFF";

/// Decodes hex digits, skipping whitespace. Only for constants.
pub(super) fn decode_hex(hex: &str) -> Vec<u8> {
    let digits: Vec<u8> = hex
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .map(|b| match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => panic!("invalid hex digit {b:#x}"),
        })
        .collect();
    assert!(digits.len().is_multiple_of(2), "odd number of hex digits");
    digits.chunks(2).map(|d| d[0] << 4 | d[1]).collect()
}

#[derive(Clone)]
pub struct Group {
    n: Vec<u8>,
    g: u8,
    params: BoxedMontyParams,
    hash: &'static digest::Algorithm,
}

impl Group {
    /// `n` must be an odd prime without leading zero bytes.
    pub fn new(n: &[u8], g: u8, hash: &'static digest::Algorithm) -> Self {
        let modulus = BoxedUint::from_be_slice_vartime(n)
            .into_odd()
            .into_option()
            .expect("SRP modulus must be odd");
        Self {
            n: n.to_vec(),
            g,
            params: BoxedMontyParams::new_vartime(modulus),
            hash,
        }
    }

    /// The 3072-bit group of RFC 5054 with SHA-512, as HomeKit uses it.
    pub fn homekit() -> Self {
        Self::new(&decode_hex(N_3072), 5, &digest::SHA512)
    }

    fn hash(&self, parts: &[&[u8]]) -> Vec<u8> {
        let mut ctx = digest::Context::new(self.hash);
        for part in parts {
            ctx.update(part);
        }
        ctx.finish().as_ref().to_vec()
    }

    fn pad(&self, bytes: &[u8]) -> Vec<u8> {
        let mut out = vec![0; self.n.len().saturating_sub(bytes.len())];
        out.extend_from_slice(bytes);
        out
    }

    /// Returns `None` when `bytes` is longer than N.
    fn element(&self, bytes: &[u8]) -> Option<BoxedMontyForm> {
        let bits = self.params.bits_precision();
        let value = BoxedUint::from_be_slice(bytes, bits).ok()?;
        Some(BoxedMontyForm::new(value, &self.params))
    }

    fn generator(&self) -> BoxedMontyForm {
        self.element(&[self.g]).expect("generator fits the group")
    }

    fn encode(value: &BoxedMontyForm) -> Vec<u8> {
        value.retrieve().to_be_bytes_trimmed_vartime().into_vec()
    }

    /// `k = H(N | PAD(g))`
    pub fn multiplier(&self) -> Vec<u8> {
        self.hash(&[&self.n, &self.pad(&[self.g])])
    }

    /// `x = H(s | H(I | ":" | P))`
    pub fn private_key(&self, salt: &[u8], user: &[u8], password: &[u8]) -> Vec<u8> {
        let inner = self.hash(&[user, b":", password]);
        self.hash(&[salt, &inner])
    }

    /// `v = g^x`
    #[cfg(test)]
    pub fn verifier(&self, x: &[u8]) -> Vec<u8> {
        Self::encode(&self.generator().pow(&exponent(x)))
    }

    /// `u = H(PAD(A) | PAD(B))`
    pub fn scrambler(&self, a_pub: &[u8], b_pub: &[u8]) -> Vec<u8> {
        self.hash(&[&self.pad(a_pub), &self.pad(b_pub)])
    }

    /// `M1 = H(H(N) xor H(g) | H(I) | s | A | B | K)`
    fn client_proof(
        &self,
        user: &[u8],
        salt: &[u8],
        a_pub: &[u8],
        b_pub: &[u8],
        key: &[u8],
    ) -> Vec<u8> {
        let h_n = self.hash(&[&self.n]);
        let h_g = self.hash(&[&[self.g]]);
        let xor: Vec<u8> = h_n.iter().zip(&h_g).map(|(a, b)| a ^ b).collect();
        let h_user = self.hash(&[user]);
        self.hash(&[&xor, &h_user, salt, trim(a_pub), trim(b_pub), key])
    }

    /// `M2 = H(A | M1 | K)`
    fn server_proof(&self, a_pub: &[u8], client_proof: &[u8], key: &[u8]) -> Vec<u8> {
        self.hash(&[trim(a_pub), client_proof, key])
    }
}

fn exponent(bytes: &[u8]) -> BoxedUint {
    BoxedUint::from_be_slice_vartime(bytes)
}

fn trim(bytes: &[u8]) -> &[u8] {
    let zeros = bytes.iter().take_while(|&&b| b == 0).count();
    &bytes[zeros..]
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub struct Session {
    pub key: Vec<u8>,
    pub proof: Vec<u8>,
}

pub struct Server {
    group: Group,
    user: Vec<u8>,
    salt: Vec<u8>,
    verifier: BoxedMontyForm,
    secret: BoxedUint,
    public: Vec<u8>,
}

impl Server {
    /// `secret` is the private value `b`.
    pub fn new(
        group: Group,
        user: &[u8],
        password: &[u8],
        salt: &[u8],
        secret: &[u8],
    ) -> Self {
        let x = group.private_key(salt, user, password);
        let verifier = group.generator().pow(&exponent(&x));
        let k = group
            .element(&group.multiplier())
            .expect("hash fits the group");
        let secret = exponent(secret);
        let public = Group::encode(&(&k * &verifier + group.generator().pow(&secret)));
        Self {
            group,
            user: user.to_vec(),
            salt: salt.to_vec(),
            verifier,
            secret,
            public,
        }
    }

    /// `B = k*v + g^b`
    pub fn public_key(&self) -> &[u8] {
        &self.public
    }

    /// `S = (A * v^u) ^ b`, or `None` when A is not a valid public key.
    pub fn premaster(&self, a_pub: &[u8]) -> Option<Vec<u8>> {
        let a = self.group.element(a_pub)?;
        if a.is_zero().to_bool() {
            return None;
        }
        let u = exponent(&self.group.scrambler(a_pub, &self.public));
        let s = (a * self.verifier.pow(&u)).pow(&self.secret);
        Some(Group::encode(&s))
    }

    /// Checks the client's proof and returns the session key and the proof
    /// to send back, or `None` when the client does not know the password.
    pub fn verify(&self, a_pub: &[u8], client_proof: &[u8]) -> Option<Session> {
        let key = self.group.hash(&[&self.premaster(a_pub)?]);
        let expected =
            self.group
                .client_proof(&self.user, &self.salt, a_pub, &self.public, &key);
        if !ct_eq(&expected, client_proof) {
            return None;
        }
        let proof = self.group.server_proof(a_pub, client_proof, &key);
        Some(Session { key, proof })
    }
}

#[cfg(test)]
pub(super) struct Client {
    group: Group,
    user: Vec<u8>,
    password: Vec<u8>,
    secret: BoxedUint,
    public: Vec<u8>,
}

#[cfg(test)]
pub(super) struct ClientSession {
    pub key: Vec<u8>,
    pub proof: Vec<u8>,
    pub expected_server_proof: Vec<u8>,
}

#[cfg(test)]
impl Client {
    pub fn new(group: Group, user: &[u8], password: &[u8], secret: &[u8]) -> Self {
        let secret = exponent(secret);
        let public = Group::encode(&group.generator().pow(&secret));
        Self {
            group,
            user: user.to_vec(),
            password: password.to_vec(),
            secret,
            public,
        }
    }

    /// `A = g^a`
    pub fn public_key(&self) -> &[u8] {
        &self.public
    }

    /// `S = (B - k * g^x) ^ (a + u * x)`
    pub fn premaster(&self, salt: &[u8], b_pub: &[u8]) -> Option<Vec<u8>> {
        use crypto_bigint::ConcatenatingMul;

        let group = &self.group;
        let b = group.element(b_pub)?;
        if b.is_zero().to_bool() {
            return None;
        }
        let k = group.element(&group.multiplier())?;
        let x = exponent(&group.private_key(salt, &self.user, &self.password));
        let u = exponent(&group.scrambler(&self.public, b_pub));
        let base = b - &k * &group.generator().pow(&x);
        let exp = self.secret.concatenating_add(u.concatenating_mul(&x));
        Some(Group::encode(&base.pow(&exp)))
    }

    pub fn session(&self, salt: &[u8], b_pub: &[u8]) -> Option<ClientSession> {
        let group = &self.group;
        let key = group.hash(&[&self.premaster(salt, b_pub)?]);
        let proof = group.client_proof(&self.user, salt, &self.public, b_pub, &key);
        let expected_server_proof = group.server_proof(&self.public, &proof, &key);
        Some(ClientSession {
            key,
            proof,
            expected_server_proof,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const N_1024: &str = "
        EEAF0AB9 ADB38DD6 9C33F80A FA8FC5E8 60726187 75FF3C0B 9EA2314C
        9C256576 D674DF74 96EA81D3 383B4813 D692C6E0 E0D5D8E2 50B98BE4
        8E495C1D 6089DAD1 5DC7D7B4 6154D6B6 CE8EF4AD 69B15D49 82559B29
        7BCF1885 C529F566 660E57EC 68EDBC3C 05726CC0 2FD4CBF4 976EAA9A
        FD5138FE 8376435B 9FC61D2F C0EB06E3";

    fn rfc5054_group() -> Group {
        Group::new(&decode_hex(N_1024), 2, &digest::SHA1_FOR_LEGACY_USE_ONLY)
    }

    /// RFC 5054 Appendix B.
    #[test]
    fn rfc5054_vectors() {
        let group = rfc5054_group();
        let salt = decode_hex("BEB25379 D1A8581E B5A72767 3A2441EE");
        let a = decode_hex(
            "60975527 035CF2AD 1989806F 0407210B C81EDC04 E2762A56 AFD529DD DA2D4393",
        );
        let b = decode_hex(
            "E487CB59 D31AC550 471E81F0 0F6928E0 1DDA08E9 74A004F4 9E61F5D1 05284D20",
        );
        let x = group.private_key(&salt, b"alice", b"password123");

        assert_eq!(
            group.multiplier(),
            decode_hex("7556AA04 5AEF2CDD 07ABAF0F 665C3E81 8913186F")
        );
        assert_eq!(
            x,
            decode_hex("94B7555A ABE9127C C58CCF49 93DB6CF8 4D16C124")
        );
        assert_eq!(
            group.verifier(&x),
            decode_hex(
                "7E273DE8 696FFC4F 4E337D05 B4B375BE B0DDE156 9E8FA00A 9886D812
                 9BADA1F1 822223CA 1A605B53 0E379BA4 729FDC59 F105B478 7E5186F5
                 C671085A 1447B52A 48CF1970 B4FB6F84 00BBF4CE BFBB1681 52E08AB5
                 EA53D15C 1AFF87B2 B9DA6E04 E058AD51 CC72BFC9 033B564E 26480D78
                 E955A5E2 9E7AB245 DB2BE315 E2099AFB"
            )
        );

        let client = Client::new(group.clone(), b"alice", b"password123", &a);
        let server = Server::new(group.clone(), b"alice", b"password123", &salt, &b);
        assert_eq!(
            client.public_key(),
            decode_hex(
                "61D5E490 F6F1B795 47B0704C 436F523D D0E560F0 C64115BB 72557EC4
                 4352E890 3211C046 92272D8B 2D1A5358 A2CF1B6E 0BFCF99F 921530EC
                 8E393561 79EAE45E 42BA92AE ACED8251 71E1E8B9 AF6D9C03 E1327F44
                 BE087EF0 6530E69F 66615261 EEF54073 CA11CF58 58F0EDFD FE15EFEA
                 B349EF5D 76988A36 72FAC47B 0769447B"
            )
        );
        assert_eq!(
            server.public_key(),
            decode_hex(
                "BD0C6151 2C692C0C B6D041FA 01BB152D 4916A1E7 7AF46AE1 05393011
                 BAF38964 DC46A067 0DD125B9 5A981652 236F99D9 B681CBF8 7837EC99
                 6C6DA044 53728610 D0C6DDB5 8B318885 D7D82C7F 8DEB75CE 7BD4FBAA
                 37089E6F 9C6059F3 88838E7A 00030B33 1EB76840 910440B1 B27AAEAE
                 EB4012B7 D7665238 A8E3FB00 4B117B58"
            )
        );
        assert_eq!(
            group.scrambler(client.public_key(), server.public_key()),
            decode_hex("CE38B959 3487DA98 554ED47D 70A7AE5F 462EF019")
        );

        let premaster = decode_hex(
            "B0DC82BA BCF30674 AE450C02 87745E79 90A3381F 63B387AA F271A10D
             233861E3 59B48220 F7C4693C 9AE12B0A 6F67809F 0876E2D0 13800D6C
             41BB59B6 D5979B5C 00A172B4 A2A5903A 0BDCAF8A 709585EB 2AFAFA8F
             3499B200 210DCC1F 10EB3394 3CD67FC8 8A2F39A4 BE5BEC4E C0A3212D
             C346D7E4 74B29EDE 8A469FFE CA686E5A",
        );
        assert_eq!(
            server.premaster(client.public_key()),
            Some(premaster.clone())
        );
        assert_eq!(
            client.premaster(&salt, server.public_key()),
            Some(premaster)
        );
    }

    #[test]
    fn homekit_group_agrees() {
        let salt = [0x5a; 16];
        let client = Client::new(Group::homekit(), b"Pair-Setup", b"3939", &[0x11; 32]);
        let server =
            Server::new(Group::homekit(), b"Pair-Setup", b"3939", &salt, &[0x22; 32]);
        let ours = client.session(&salt, server.public_key()).unwrap();
        let theirs = server.verify(client.public_key(), &ours.proof).unwrap();
        assert_eq!(ours.key.len(), 64);
        assert_eq!(ours.key, theirs.key);
        assert_eq!(ours.expected_server_proof, theirs.proof);
    }

    #[test]
    fn wrong_password_fails() {
        let salt = [0x5a; 16];
        let client = Client::new(Group::homekit(), b"Pair-Setup", b"1234", &[0x11; 32]);
        let server =
            Server::new(Group::homekit(), b"Pair-Setup", b"3939", &salt, &[0x22; 32]);
        let ours = client.session(&salt, server.public_key()).unwrap();
        assert!(server.verify(client.public_key(), &ours.proof).is_none());
        assert!(server.verify(client.public_key(), &[]).is_none());
    }

    #[test]
    fn degenerate_public_keys_are_rejected() {
        let group = Group::homekit();
        let server =
            Server::new(group.clone(), b"Pair-Setup", b"3939", &[1; 16], &[2; 32]);
        assert!(server.premaster(&[]).is_none());
        assert!(server.premaster(&[0; 384]).is_none());
        assert!(server.premaster(&group.n).is_none());
        assert!(server.premaster(&[1; 385]).is_none());
    }
}

//! Public account ids as the LEZ wallet prints and takes them: 32 bytes in base58, optionally
//! prefixed `Public/`.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// A public account id, validated as 32 bytes of base58. Stored as bare base58.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PublicId(String);

impl TryFrom<String> for PublicId {
    type Error = anyhow::Error;
    fn try_from(text: String) -> Result<Self> {
        Self::parse(&text)
    }
}

impl From<PublicId> for String {
    fn from(id: PublicId) -> Self {
        id.0
    }
}

impl PublicId {
    /// Accepts `Public/<base58>` or bare `<base58>`. Refuses private ids: the faucet pays in
    /// public, and a public payment to a private id would be lost.
    pub fn parse(text: &str) -> Result<Self> {
        if text.starts_with("Private/") {
            bail!(
                "{text} is a private account; fund a public one and move it privately from there"
            );
        }
        let id = text.strip_prefix("Public/").unwrap_or(text);
        match bs58::decode(id).into_vec() {
            Ok(bytes) if bytes.len() == 32 => Ok(Self(id.to_owned())),
            _ => bail!("{text} is not an account id (32 bytes of base58)"),
        }
    }

    /// From 64 hex characters, the form `lez_core` returns.
    pub fn from_hex(hex: &str) -> Result<Self> {
        match hex32(hex) {
            Some(bytes) => Ok(Self(bs58::encode(bytes).into_string())),
            None => bail!("{hex} is not an account id (64 hex characters)"),
        }
    }

    /// The public account whose nonce-0 key is `key`, an initial key as `initial_key_of` gives
    /// it: `Sha256(PREFIX || Sha256(PREFIX_SCHNORR || commitment))`, as LEZ v0.4.1 derives it.
    pub fn of_initial_key(key: &str) -> Result<Self> {
        let commitment = key
            .strip_prefix(SCHNORR)
            .and_then(hex32)
            .with_context(|| format!("{key} is not an initial key (00 and 64 hex characters)"))?;
        let inner = sha256(&[PREFIX_SCHNORR, &commitment]);
        Ok(Self(
            bs58::encode(sha256(&[PUBLIC_PREFIX, &inner])).into_string(),
        ))
    }

    /// The bare base58 id.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `Public/<base58>`, the form wallet commands take.
    pub fn wallet_form(&self) -> String {
        format!("Public/{}", self.0)
    }

    /// The id as 64 hex characters, the form `lez_core` takes (`program_id_hex`).
    pub fn hex(&self) -> String {
        let bytes = bs58::decode(&self.0)
            .into_vec()
            .expect("validated in parse");
        hex(&bytes)
    }
}

/// LEZ v0.4.1's domain tags, each 32 bytes.
const PUBLIC_PREFIX: &[u8] = b"/LEE/v0.3/AccountId/Public/\x00\x00\x00\x00\x00";
const PREFIX_SCHNORR: &[u8] = b"/LEE/v0.3/AccountId/Public/Schn/";
const KEY_SEED: &[u8] =
    b"/LEE/v0.3/KeySeed/\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";
const KEY_GEN: &[u8] = b"/LEE/v0.3/KeyGen/Schnorr/\x00\x00\x00\x00\x00\x00\x00";
const KEY_COMMITMENT: &[u8] = b"/LEE/v0.3/KeyCommitment/Schnorr/";

/// The key type byte an initial key starts with, in hex: Schnorr, the only type a public
/// account's nonce-0 key has.
const SCHNORR: &str = "00";

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    parts
        .iter()
        .fold(Sha256::new(), |hasher, part| hasher.chain_update(part))
        .finalize()
        .into()
}

/// The initial key of the public account `secret` (64 hex digits) controls, as LEZ v0.4.1
/// writes it: `00` (Schnorr) and the commitment to its nonce-0 key, 66 hex digits. What a
/// genesis funds, `send --to-initial-key` pays and `wallet account get --keys` prints.
///
/// The nonce-0 key comes from a seed of the secret, the key type and the nonce, as the first
/// of 256 hashes of it that is a valid secp256k1 scalar; the commitment is the hash of its
/// x-only public key.
pub fn initial_key_of(secret: &str) -> Result<String> {
    use k256::elliptic_curve::sec1::ToEncodedPoint;
    let secret = hex32(secret).context("a secret is 64 hex characters")?;
    let nonce_zero = 0u128.to_le_bytes();
    let seed = sha256(&[KEY_SEED, &secret, &[0], &nonce_zero]);
    let signing_key = (0..=u8::MAX)
        .find_map(|counter| {
            let candidate = sha256(&[KEY_GEN, &seed, &[counter]]);
            k256::SecretKey::from_bytes(&candidate.into()).ok()
        })
        .context("no valid key among 256 candidates")?;
    let point = signing_key.public_key().to_encoded_point(false);
    let x = point.x().context("the public key has no x coordinate")?;
    let commitment = sha256(&[KEY_COMMITMENT, x]);
    Ok(format!("{SCHNORR}{}", hex(&commitment)))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 32 bytes from 64 hex characters.
fn hex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let bytes = (0..64)
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    bytes.try_into().ok()
}

/// The first `Public/<id>` in wallet output, e.g. from
/// `Generated new account with account_id Public/<id> at path /0`.
pub fn first_public_id(output: &str) -> Option<PublicId> {
    output
        .split(|c: char| c.is_whitespace())
        .filter_map(|word| word.strip_prefix("Public/"))
        .find_map(|id| PublicId::parse(id).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_an_initial_key_and_its_account_id_as_the_wallet_does() {
        // From LEZ v0.4.1's wallet: `account import public --secret <s>`, then
        // `account get --keys`, for LEZ's two test secrets; and `account new public`, which
        // prints the initial key it made.
        for (secret, key, id) in [
            (
                "10a26a9aec7d34b82364eeae45c5294dbb0a764b000b94eeb9b58511dc487c4d",
                "00f00d1e62fa5278307fbde46d84a022f571caff20c157b2831884cc3cc2ae4c29",
                "7VDm7YRPvimbZgCzuFqCGf6RwPsTV3XY5W9DzT71oain",
            ),
            (
                "717940b1cc55e5d6b2066dbf1d9a3f26f212f4db08d02388177fcfedd8a9be1b",
                "000223ea30d102c2f066dca058325ee30af21c23cf4dd9a16c3e4ab190ba0b49cb",
                "6AtC7ekAeMXh9QgiBoUnsb69SVEnCy9DMhCy4nmJDbkh",
            ),
        ] {
            assert_eq!(initial_key_of(secret).unwrap(), key);
            assert_eq!(PublicId::of_initial_key(key).unwrap().as_str(), id);
        }
        let made = "002368bd9faed654ec2b95a6141dc3aaef46cac081e36a15bf6669ebce2685b29d";
        assert_eq!(
            PublicId::of_initial_key(made).unwrap().as_str(),
            "6im8jLrRtqamrDJGBfQgf7GiFov6MJW5U5vVMTbV6bP7"
        );
    }

    #[test]
    fn refuses_malformed_secrets_and_initial_keys() {
        assert!(initial_key_of("zz").is_err());
        let commitment = "f00d1e62fa5278307fbde46d84a022f571caff20c157b2831884cc3cc2ae4c29";
        for bad in [
            "",
            "abc",
            commitment,
            &format!("01{commitment}"),
            &format!("00{commitment}00"),
        ] {
            assert!(PublicId::of_initial_key(bad).is_err(), "{bad:?}");
        }
    }

    // A real account id from the LEZ testnet, in base58 and in hex.
    const SAMPLE_ID: &str = "HpavNGFYxjyhLsy171aXsvv146yUeXmRWiho22uvT43d";
    const SAMPLE_HEX: &str = "f9eba477278c918fadafbcb4a6463e947d0fd8de344b5431ee0aa3cd41d7e3a4";

    #[test]
    fn parses_bare_and_prefixed_ids() {
        assert_eq!(PublicId::parse(SAMPLE_ID).unwrap().as_str(), SAMPLE_ID);
        let prefixed = PublicId::parse(&format!("Public/{SAMPLE_ID}")).unwrap();
        assert_eq!(prefixed.as_str(), SAMPLE_ID);
        assert_eq!(prefixed.wallet_form(), format!("Public/{SAMPLE_ID}"));
    }

    #[test]
    fn converts_to_and_from_hex() {
        assert_eq!(PublicId::parse(SAMPLE_ID).unwrap().hex(), SAMPLE_HEX);
        assert_eq!(PublicId::from_hex(SAMPLE_HEX).unwrap().as_str(), SAMPLE_ID);
        for bad in [
            "",
            "f9",
            &SAMPLE_HEX[..63],
            &format!("{SAMPLE_HEX}00"),
            &"zz".repeat(32),
        ] {
            assert!(PublicId::from_hex(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn refuses_private_and_malformed_ids() {
        assert!(PublicId::parse(&format!("Private/{SAMPLE_ID}")).is_err());
        assert!(PublicId::parse("not-base58-0OIl").is_err());
        assert!(PublicId::parse("abc").is_err(), "too short");
    }

    #[test]
    fn finds_the_new_account_in_wallet_output() {
        let output = format!(
            "Stored persistent accounts at /w/storage.json\n\
             Generated new account with account_id Public/{SAMPLE_ID} at path /0\n\
             With pk deb1830a"
        );
        assert_eq!(first_public_id(&output).unwrap().as_str(), SAMPLE_ID);
        assert!(first_public_id("no account here").is_none());
    }
}

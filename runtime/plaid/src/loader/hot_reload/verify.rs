use super::config::{
    HashAlgorithm, ManifestSignatureConfiguration, PublicKeyAlgorithm, ReloadSourceConfiguration,
};
use super::HotReloadError;

#[cfg(feature = "aws")]
use crate::get_aws_sdk_config;

/// Internal verifier abstraction.
///
/// The manifest format only needs to know "verify these bytes with this
/// detached signature". Keeping the actual backend behind this enum means new
/// algorithms or external verifiers can be added without changing the reload
/// loop or manifest fetching logic.
pub(super) enum ManifestVerifier {
    None,
    #[cfg(feature = "aws")]
    Kms {
        client: aws_sdk_kms::Client,
        key_id: String,
    },
    PublicKey {
        verifier: PinnedPublicKeyVerifier,
    },
}

impl ManifestVerifier {
    pub(super) async fn new(
        config: &ManifestSignatureConfiguration,
        source: &ReloadSourceConfiguration,
    ) -> Result<Self, HotReloadError> {
        #[cfg(not(feature = "aws"))]
        let _ = source;

        match config {
            ManifestSignatureConfiguration::None => Ok(Self::None),
            #[cfg(feature = "aws")]
            ManifestSignatureConfiguration::Kms {
                key_id,
                authentication,
                ..
            } => {
                let authentication = authentication
                    .as_ref()
                    .or(match source {
                        ReloadSourceConfiguration::S3(s3) => Some(&s3.authentication),
                        ReloadSourceConfiguration::Local(_) => None,
                    })
                    .ok_or_else(|| {
                        HotReloadError::Configuration(
                            "KMS signature verification requires an authentication configuration"
                                .to_string(),
                        )
                    })?;
                let sdk_config = get_aws_sdk_config(authentication).await;
                Ok(Self::Kms {
                    client: aws_sdk_kms::Client::new(&sdk_config),
                    key_id: key_id.clone(),
                })
            }
            ManifestSignatureConfiguration::PublicKey {
                algorithm,
                public_key,
                ..
            } => Ok(Self::PublicKey {
                verifier: PinnedPublicKeyVerifier::new(*algorithm, public_key)?,
            }),
        }
    }

    pub(super) async fn verify(
        &self,
        manifest_bytes: &[u8],
        signature: &[u8],
    ) -> Result<(), HotReloadError> {
        match self {
            Self::None => Ok(()),
            #[cfg(feature = "aws")]
            Self::Kms { client, key_id } => {
                verify_kms_signature(client, key_id, manifest_bytes, signature).await
            }
            Self::PublicKey { verifier } => verifier.verify(manifest_bytes, signature),
        }
    }
}

/// A parsed pinned key and the scheme used to verify with it.
pub(super) struct PinnedPublicKeyVerifier {
    algorithm: PublicKeyAlgorithm,
    key: PinnedPublicKey,
}

enum PinnedPublicKey {
    EcdsaP384(p384::ecdsa::VerifyingKey),
    Rsa(rsa::RsaPublicKey),
}

impl PinnedPublicKeyVerifier {
    fn new(algorithm: PublicKeyAlgorithm, public_key: &str) -> Result<Self, HotReloadError> {
        let key = if algorithm.is_ecdsa() {
            PinnedPublicKey::EcdsaP384(parse_p384_public_key(public_key)?)
        } else {
            PinnedPublicKey::Rsa(parse_rsa_public_key(public_key)?)
        };

        Ok(Self { algorithm, key })
    }

    fn verify(&self, manifest_bytes: &[u8], signature: &[u8]) -> Result<(), HotReloadError> {
        let hash = self.algorithm.digest();
        let candidates = digest_candidates(hash, manifest_bytes);

        match (&self.key, self.algorithm) {
            (PinnedPublicKey::EcdsaP384(key), _) => {
                verify_ecdsa_p384_signature(key, &candidates, signature)
            }
            (PinnedPublicKey::Rsa(key), algorithm) if algorithm.is_pss() => {
                verify_rsa_pss_signature(key, hash, &candidates, signature)
            }
            (PinnedPublicKey::Rsa(key), _) => {
                verify_rsa_pkcs1_signature(key, hash, &candidates, signature)
            }
        }
    }
}

/// Verify a manifest signature produced by `aws kms sign` over the SHA-256
/// digest of the manifest bytes.
#[cfg(feature = "aws")]
async fn verify_kms_signature(
    client: &aws_sdk_kms::Client,
    key_id: &str,
    manifest_bytes: &[u8],
    signature: &[u8],
) -> Result<(), HotReloadError> {
    // Different publishing scripts commonly pass the digest to `aws kms sign`
    // as raw bytes, base64, or hexadecimal. They are all representations of the
    // same SHA-256 digest, so accept whichever form was used rather than
    // requiring every rules repository to change its signing command.
    let candidates = digest_candidates(HashAlgorithm::Sha256, manifest_bytes);

    let mut last_error = String::from("KMS reported an invalid manifest signature");

    for candidate in candidates {
        match client
            .verify()
            .key_id(key_id)
            .message(aws_sdk_kms::primitives::Blob::new(candidate))
            .message_type(aws_sdk_kms::types::MessageType::Digest)
            .signing_algorithm(aws_sdk_kms::types::SigningAlgorithmSpec::EcdsaSha256)
            .signature(aws_sdk_kms::primitives::Blob::new(signature.to_vec()))
            .send()
            .await
        {
            Ok(result) if result.signature_valid => return Ok(()),
            Ok(_) => continue,
            Err(e) => last_error = format!("KMS verify call failed: {e}"),
        }
    }

    Err(HotReloadError::Verification(last_error))
}

/// Verify an ECDSA P-384 signature over one of the digest encodings.
fn verify_ecdsa_p384_signature(
    key: &p384::ecdsa::VerifyingKey,
    candidates: &[Vec<u8>],
    signature: &[u8],
) -> Result<(), HotReloadError> {
    use p384::ecdsa::{signature::hazmat::PrehashVerifier, Signature as EcdsaSignature};

    let signature = EcdsaSignature::from_der(signature)
        .or_else(|_| EcdsaSignature::from_slice(signature))
        .map_err(|e| {
            HotReloadError::Verification(format!(
                "pinned ECDSA P-384 signature is not valid DER or raw ECDSA: {e}"
            ))
        })?;

    for candidate in candidates {
        if key.verify_prehash(candidate, &signature).is_ok() {
            return Ok(());
        }
    }

    Err(HotReloadError::Verification(
        "pinned ECDSA P-384 key rejected the manifest signature".to_string(),
    ))
}

/// Verify an RSA PKCS#1 v1.5 signature over one of the digest encodings.
fn verify_rsa_pkcs1_signature(
    key: &rsa::RsaPublicKey,
    hash: HashAlgorithm,
    candidates: &[Vec<u8>],
    signature: &[u8],
) -> Result<(), HotReloadError> {
    use rsa::sha2::{Sha256, Sha384, Sha512};
    use rsa::Pkcs1v15Sign;

    for candidate in candidates {
        let result = match hash {
            HashAlgorithm::Sha256 => {
                key.verify(Pkcs1v15Sign::new::<Sha256>(), candidate, signature)
            }
            HashAlgorithm::Sha384 => {
                key.verify(Pkcs1v15Sign::new::<Sha384>(), candidate, signature)
            }
            HashAlgorithm::Sha512 => {
                key.verify(Pkcs1v15Sign::new::<Sha512>(), candidate, signature)
            }
        };

        if result.is_ok() {
            return Ok(());
        }
    }

    Err(HotReloadError::Verification(
        "pinned RSA key rejected the PKCS#1 manifest signature".to_string(),
    ))
}

/// Verify an RSA-PSS signature over one of the digest encodings.
fn verify_rsa_pss_signature(
    key: &rsa::RsaPublicKey,
    hash: HashAlgorithm,
    candidates: &[Vec<u8>],
    signature: &[u8],
) -> Result<(), HotReloadError> {
    use rsa::sha2::{Sha256, Sha384, Sha512};
    use rsa::Pss;

    for candidate in candidates {
        let result = match hash {
            HashAlgorithm::Sha256 => key.verify(Pss::new::<Sha256>(), candidate, signature),
            HashAlgorithm::Sha384 => key.verify(Pss::new::<Sha384>(), candidate, signature),
            HashAlgorithm::Sha512 => key.verify(Pss::new::<Sha512>(), candidate, signature),
        };

        if result.is_ok() {
            return Ok(());
        }
    }

    Err(HotReloadError::Verification(
        "pinned RSA key rejected the PSS manifest signature".to_string(),
    ))
}

/// Parse an ECDSA P-384 public key from PEM, base64 DER, or hex/base64 SEC1.
///
/// `aws kms get-public-key --query PublicKey --output text` returns the
/// base64-encoded DER SubjectPublicKeyInfo form, which is the easiest value to
/// paste into configuration. PEM is also accepted for parity with common key
/// tooling.
fn parse_p384_public_key(value: &str) -> Result<p384::ecdsa::VerifyingKey, HotReloadError> {
    use p384::ecdsa::VerifyingKey;
    use p384::pkcs8::DecodePublicKey;

    let trimmed = value.trim();
    if trimmed.contains("BEGIN PUBLIC KEY") {
        return VerifyingKey::from_public_key_pem(trimmed).map_err(|e| {
            HotReloadError::Configuration(format!("invalid ECDSA P-384 public key PEM: {e}"))
        });
    }

    for bytes in decode_key_candidates(trimmed)? {
        if let Ok(key) = VerifyingKey::from_public_key_der(&bytes) {
            return Ok(key);
        }
        if let Ok(key) = VerifyingKey::from_sec1_bytes(&bytes) {
            return Ok(key);
        }
    }

    Err(HotReloadError::Configuration(
        "pinned public key is not a valid ECDSA P-384 SubjectPublicKeyInfo or SEC1 point"
            .to_string(),
    ))
}

/// Parse an RSA public key from PEM, base64 DER, or hex DER.
///
/// Both SubjectPublicKeyInfo (the form returned by KMS) and PKCS#1
/// `RSAPublicKey` encodings are accepted. Keys smaller than 2048 bits are
/// rejected regardless of the configured algorithm.
fn parse_rsa_public_key(value: &str) -> Result<rsa::RsaPublicKey, HotReloadError> {
    use rsa::pkcs1::DecodeRsaPublicKey;
    use rsa::pkcs8::DecodePublicKey;
    use rsa::traits::PublicKeyParts;
    use rsa::RsaPublicKey;

    let trimmed = value.trim();
    let key = if trimmed.contains("BEGIN RSA PUBLIC KEY") {
        RsaPublicKey::from_pkcs1_pem(trimmed)
            .map_err(|e| HotReloadError::Configuration(format!("invalid RSA public key: {e}")))?
    } else if trimmed.contains("BEGIN PUBLIC KEY") {
        RsaPublicKey::from_public_key_pem(trimmed)
            .map_err(|e| HotReloadError::Configuration(format!("invalid RSA public key: {e}")))?
    } else {
        let mut parsed = None;
        for bytes in decode_key_candidates(trimmed)? {
            if let Ok(key) = RsaPublicKey::from_public_key_der(&bytes) {
                parsed = Some(key);
                break;
            }
            if let Ok(key) = RsaPublicKey::from_pkcs1_der(&bytes) {
                parsed = Some(key);
                break;
            }
        }
        parsed.ok_or_else(|| {
            HotReloadError::Configuration(
                "pinned public key is not a valid RSA SubjectPublicKeyInfo or PKCS#1 key"
                    .to_string(),
            )
        })?
    };

    if key.size() < 256 {
        return Err(HotReloadError::Configuration(format!(
            "RSA public key is {} bits; at least 2048 bits are required",
            key.size() * 8
        )));
    }

    Ok(key)
}

/// Decode a configured key from base64 or hex. Hex strings are also valid
/// base64, so both decoders are attempted and both results returned.
fn decode_key_candidates(value: &str) -> Result<Vec<Vec<u8>>, HotReloadError> {
    let compact: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    let mut candidates = Vec::new();

    if let Ok(bytes) = base64::decode(&compact) {
        candidates.push(bytes);
    }
    if let Ok(bytes) = hex::decode(&compact) {
        candidates.push(bytes);
    }

    if candidates.is_empty() {
        Err(HotReloadError::Configuration(
            "pinned public key is neither PEM, base64 DER, nor hex DER/SEC1".to_string(),
        ))
    } else {
        Ok(candidates)
    }
}

/// The same digest in the encodings commonly used by signing scripts.
fn digest_candidates(hash: HashAlgorithm, manifest_bytes: &[u8]) -> [Vec<u8>; 3] {
    let digest = hash.digest(manifest_bytes);
    [
        digest.clone(),
        base64::encode(&digest).into_bytes(),
        hex::encode(&digest).into_bytes(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p384_verification_accepts_der_signature_over_digest() {
        use p384::ecdsa::signature::hazmat::PrehashSigner;
        use p384::ecdsa::SigningKey;
        use p384::pkcs8::EncodePublicKey;

        let secret = p384::SecretKey::from_slice(&[7u8; 48]).unwrap();
        let signing_key = SigningKey::from(secret);
        let public_key = signing_key.verifying_key().to_public_key_der().unwrap();
        let public_key_b64 = base64::encode(public_key.as_bytes());

        let verifier =
            PinnedPublicKeyVerifier::new(PublicKeyAlgorithm::EcdsaP384Sha384, &public_key_b64)
                .unwrap();
        let manifest = b"manifest bytes signed by a pinned key";
        let digest = ring::digest::digest(&ring::digest::SHA384, manifest);
        let signature: p384::ecdsa::Signature = signing_key.sign_prehash(digest.as_ref()).unwrap();
        let signature_der = signature.to_der();

        verifier.verify(manifest, signature_der.as_bytes()).unwrap();
        assert!(verifier
            .verify(b"different bytes", signature_der.as_bytes())
            .is_err());
    }

    #[test]
    fn rsa_pkcs1_and_pss_verification_accept_der_signatures() {
        use rsa::pkcs8::EncodePublicKey;
        use rsa::rand_core::OsRng;
        use rsa::sha2::{Digest, Sha256};
        use rsa::{Pkcs1v15Sign, Pss, RsaPrivateKey, RsaPublicKey};

        let mut rng = OsRng;
        let private_key = RsaPrivateKey::new(&mut rng, 2048).unwrap();
        let public_key = RsaPublicKey::from(&private_key);
        let public_key_der = public_key.to_public_key_der().unwrap();
        let public_key_b64 = base64::encode(public_key_der.as_bytes());
        let manifest = b"manifest bytes signed by an RSA key";
        let digest = Sha256::digest(manifest);

        let pkcs1_verifier =
            PinnedPublicKeyVerifier::new(PublicKeyAlgorithm::RsaPkcs1Sha256, &public_key_b64)
                .unwrap();
        let pkcs1_signature = private_key
            .sign(Pkcs1v15Sign::new::<Sha256>(), &digest)
            .unwrap();
        pkcs1_verifier.verify(manifest, &pkcs1_signature).unwrap();
        assert!(pkcs1_verifier
            .verify(b"different bytes", &pkcs1_signature)
            .is_err());

        let pss_verifier =
            PinnedPublicKeyVerifier::new(PublicKeyAlgorithm::RsaPssSha256, &public_key_b64)
                .unwrap();
        let pss_signature = private_key
            .sign_with_rng(&mut rng, Pss::new::<Sha256>(), &digest)
            .unwrap();
        pss_verifier.verify(manifest, &pss_signature).unwrap();
        assert!(pss_verifier
            .verify(b"different bytes", &pss_signature)
            .is_err());
    }
}

//! Token logins (`[oidc]`): a client logs in with a JWT its identity provider signed, an ID or access token, instead
//! of a password. The server checks the token's signature with the provider's public keys (a JWKS file, `jwks_path`),
//! its issuer, its audience and its expiry, and takes the user's name from one of its claims (`user_claim`). The user
//! must still be one of `[[users]]`, whose `databases` say what it may open.
//!
//! Only asymmetric signatures are taken: RS256, RS384, RS512, ES256 and ES384, checked with `ring`. `none` and the
//! HMAC algorithms are refused, so a public key can't be used as a shared secret. A token whose key id the keys
//! don't have makes the server read the JWKS file again, at most once every [`RELOAD_EVERY`], so a provider's new key
//! is taken once the file has it, without a restart.

use crate::config::Oidc;
use crate::lock;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{self, RsaPublicKeyComponents, UnparsedPublicKey, VerificationAlgorithm};
use serde::Deserialize;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How often a token with an unknown key id may make the server read the JWKS file again.
const RELOAD_EVERY: Duration = Duration::from_secs(10);

pub(crate) struct Verifier {
    config: Oidc,
    keys: Mutex<Keys>,
}

impl std::fmt::Debug for Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Verifier")
            .field("issuer", &self.config.issuer)
            .finish_non_exhaustive()
    }
}

struct Keys {
    keys: Vec<Key>,
    read: Instant,
}

/// A public key of the JWKS file.
#[derive(Clone, Debug)]
struct Key {
    id: Option<String>,
    /// the algorithm the key is for, if the file says
    algorithm: Option<String>,
    material: Material,
}

#[derive(Clone, Debug)]
enum Material {
    Rsa {
        n: Vec<u8>,
        e: Vec<u8>,
    },
    /// an uncompressed point (`04 || x || y`) on `curve`
    Ec {
        curve: String,
        point: Vec<u8>,
    },
}

/// A JWK as JSON: only the members the server reads.
#[derive(Deserialize)]
struct Jwk {
    kty: String,
    kid: Option<String>,
    alg: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    n: Option<String>,
    e: Option<String>,
    crv: Option<String>,
    x: Option<String>,
    y: Option<String>,
}

#[derive(Deserialize)]
struct JwkSet {
    keys: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: Option<String>,
}

/// Reads the keys of a JWKS document: those for signatures that the server can check. Others (encryption keys,
/// symmetric keys, other curves) are left out.
fn parse_keys(text: &str) -> Result<Vec<Key>, String> {
    let set: JwkSet = serde_json::from_str(text).map_err(|error| format!("not a JWKS document: {error}"))?;
    let decode = |field: &Option<String>| field.as_deref().and_then(|text| URL_SAFE_NO_PAD.decode(text).ok());
    let mut keys = Vec::new();
    for value in set.keys {
        let Ok(jwk) = serde_json::from_value::<Jwk>(value) else {
            continue;
        };
        if jwk.usage.as_deref().is_some_and(|usage| usage != "sig") {
            continue;
        }
        let material = match jwk.kty.as_str() {
            "RSA" => match (decode(&jwk.n), decode(&jwk.e)) {
                (Some(n), Some(e)) => Material::Rsa { n, e },
                _ => continue,
            },
            "EC" => match (jwk.crv.as_deref(), decode(&jwk.x), decode(&jwk.y)) {
                (Some(curve @ ("P-256" | "P-384")), Some(x), Some(y)) => {
                    let mut point = vec![0x04];
                    point.extend(x);
                    point.extend(y);
                    Material::Ec {
                        curve: curve.to_string(),
                        point,
                    }
                }
                _ => continue,
            },
            _ => continue,
        };
        keys.push(Key {
            id: jwk.kid,
            algorithm: jwk.alg,
            material,
        });
    }
    Ok(keys)
}

fn read_keys(config: &Oidc) -> Result<Vec<Key>, String> {
    let text = std::fs::read_to_string(&config.jwks_path)
        .map_err(|error| format!("oidc.jwks_path {}: {error}", config.jwks_path.display()))?;
    let keys = parse_keys(&text).map_err(|error| format!("oidc.jwks_path {}: {error}", config.jwks_path.display()))?;
    if keys.is_empty() {
        return Err(format!(
            "oidc.jwks_path {}: no RSA or P-256/P-384 signing key in it",
            config.jwks_path.display()
        ));
    }
    Ok(keys)
}

/// The algorithm `ring` checks a signature of JWT algorithm `alg` with, made with `material`.
fn algorithm(alg: &str, material: &Material) -> Option<&'static dyn VerificationAlgorithm> {
    Some(match (alg, material) {
        ("RS256", Material::Rsa { .. }) => &signature::RSA_PKCS1_2048_8192_SHA256,
        ("RS384", Material::Rsa { .. }) => &signature::RSA_PKCS1_2048_8192_SHA384,
        ("RS512", Material::Rsa { .. }) => &signature::RSA_PKCS1_2048_8192_SHA512,
        ("ES256", Material::Ec { curve, .. }) if curve == "P-256" => &signature::ECDSA_P256_SHA256_FIXED,
        ("ES384", Material::Ec { curve, .. }) if curve == "P-384" => &signature::ECDSA_P384_SHA384_FIXED,
        _ => return None,
    })
}

impl Key {
    fn verifies(&self, alg: &str, message: &[u8], signature: &[u8]) -> bool {
        if self.algorithm.as_deref().is_some_and(|own| own != alg) {
            return false;
        }
        let Some(algorithm) = algorithm(alg, &self.material) else {
            return false;
        };
        match &self.material {
            Material::Rsa { n, e } => {
                let Some(parameters) = rsa_parameters(alg) else {
                    return false;
                };
                RsaPublicKeyComponents { n, e }
                    .verify(parameters, message, signature)
                    .is_ok()
            }
            Material::Ec { point, .. } => UnparsedPublicKey::new(algorithm, point)
                .verify(message, signature)
                .is_ok(),
        }
    }
}

fn rsa_parameters(alg: &str) -> Option<&'static signature::RsaParameters> {
    Some(match alg {
        "RS256" => &signature::RSA_PKCS1_2048_8192_SHA256,
        "RS384" => &signature::RSA_PKCS1_2048_8192_SHA384,
        "RS512" => &signature::RSA_PKCS1_2048_8192_SHA512,
        _ => return None,
    })
}

/// Whether `text` looks like a JWT (three base64url parts), not a session token of the server's (hex).
pub(crate) fn looks_like_jwt(text: &str) -> bool {
    text.split('.').count() == 3
}

impl Verifier {
    /// The verifier of `config`, with the keys of its JWKS file; fails when the file can't be read or has no key.
    pub(crate) fn new(config: &Oidc) -> Result<Self, String> {
        let keys = read_keys(config)?;
        Ok(Verifier {
            config: config.clone(),
            keys: Mutex::new(Keys {
                keys,
                read: Instant::now(),
            }),
        })
    }

    /// The user a token logs in, or why it doesn't: a bad signature, another issuer or audience, an expired token.
    pub(crate) fn user(&self, token: &str) -> Result<String, String> {
        self.user_at(token, SystemTime::now())
    }

    fn user_at(&self, token: &str, now: SystemTime) -> Result<String, String> {
        let mut parts = token.split('.');
        let (Some(header), Some(payload), Some(signature), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err("not a JWT".into());
        };
        let decode = |part: &str, what: &str| {
            URL_SAFE_NO_PAD
                .decode(part)
                .map_err(|_| format!("the token's {what} is not base64url"))
        };
        let header: Header = serde_json::from_slice(&decode(header, "header")?)
            .map_err(|_| "the token's header is not a JWT header".to_string())?;
        let signature = decode(signature, "signature")?;
        if !matches!(header.alg.as_str(), "RS256" | "RS384" | "RS512" | "ES256" | "ES384") {
            return Err(format!("the token is signed with {}, which is not taken", header.alg));
        }
        let message = &token.as_bytes()[..token.rfind('.').expect("three parts")];
        if !self.signature_verifies(&header, message, &signature) {
            return Err("the token's signature is not one of the provider's keys".into());
        }
        let claims: serde_json::Value = serde_json::from_slice(&decode(payload, "claims")?)
            .map_err(|_| "the token's claims are not JSON".to_string())?;
        self.check_claims(&claims, now)
    }

    /// Whether one of the keys verifies the signature; reads the keys again for a key id it doesn't know.
    fn signature_verifies(&self, header: &Header, message: &[u8], signature: &[u8]) -> bool {
        let matching = |keys: &[Key]| -> Vec<Key> {
            keys.iter()
                .filter(|key| header.kid.is_none() || key.id == header.kid)
                .cloned()
                .collect()
        };
        let mut candidates = matching(&lock(&self.keys).keys);
        if candidates.is_empty() && header.kid.is_some() {
            let mut keys = lock(&self.keys);
            if keys.read.elapsed() >= RELOAD_EVERY {
                keys.read = Instant::now();
                match read_keys(&self.config) {
                    Ok(read) => keys.keys = read,
                    Err(error) => tracing::warn!(target: "pintail_server::login", %error, "JWKS not read again"),
                }
            }
            candidates = matching(&keys.keys);
        }
        candidates
            .iter()
            .any(|key| key.verifies(&header.alg, message, signature))
    }

    fn check_claims(&self, claims: &serde_json::Value, now: SystemTime) -> Result<String, String> {
        let config = &self.config;
        if claims["iss"].as_str() != Some(config.issuer.as_str()) {
            return Err(format!("the token's issuer is not {:?}", config.issuer));
        }
        let audience_is_ours = match &claims["aud"] {
            serde_json::Value::String(audience) => *audience == config.audience,
            serde_json::Value::Array(audiences) => audiences.iter().any(|audience| *audience == *config.audience),
            _ => false,
        };
        if !audience_is_ours {
            return Err(format!("the token is not for audience {:?}", config.audience));
        }
        let now = now.duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
        let Some(expires) = claims["exp"].as_u64() else {
            return Err("the token has no expiry (exp)".into());
        };
        if now > expires.saturating_add(config.leeway_secs) {
            return Err("the token has expired".into());
        }
        if let Some(not_before) = claims["nbf"].as_u64()
            && now.saturating_add(config.leeway_secs) < not_before
        {
            return Err("the token is not valid yet (nbf)".into());
        }
        match claims[config.user_claim.as_str()].as_str() {
            Some(user) if !user.is_empty() => Ok(user.to_string()),
            _ => Err(format!(
                "the token has no {:?} claim to name its user",
                config.user_claim
            )),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};

    /// An ES256 key, and its JWKS document with key id `kid`.
    pub(crate) fn es256_key(kid: &str) -> (EcdsaKeyPair, String) {
        let random = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &random).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &random).unwrap();
        let point = pair.public_key().as_ref();
        let jwks = serde_json::json!({"keys": [{
            "kty": "EC", "crv": "P-256", "kid": kid, "use": "sig", "alg": "ES256",
            "x": URL_SAFE_NO_PAD.encode(&point[1..33]), "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
        }]});
        (pair, jwks.to_string())
    }

    /// A JWT of `claims` signed by `key` with key id `kid`.
    pub(crate) fn sign(key: &EcdsaKeyPair, kid: &str, claims: &serde_json::Value) -> String {
        let header = serde_json::json!({"alg": "ES256", "typ": "JWT", "kid": kid});
        let message = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let signature = key.sign(&SystemRandom::new(), message.as_bytes()).unwrap();
        format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature.as_ref()))
    }

    fn now() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
    }

    fn verifier(jwks: &str) -> (Verifier, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "pintail-jwks-{}-{}.json",
            std::process::id(),
            now() as u128 * 1000 + u128::from(rand_suffix())
        ));
        std::fs::write(&path, jwks).unwrap();
        let config = Oidc {
            issuer: "https://id.example".into(),
            audience: "pintail".into(),
            jwks_path: path.clone(),
            user_claim: "email".into(),
            leeway_secs: 30,
        };
        (Verifier::new(&config).unwrap(), path)
    }

    fn rand_suffix() -> u16 {
        let mut bytes = [0u8; 2];
        ring::rand::SecureRandom::fill(&SystemRandom::new(), &mut bytes).unwrap();
        u16::from_le_bytes(bytes)
    }

    fn claims() -> serde_json::Value {
        serde_json::json!({"iss": "https://id.example", "aud": ["other", "pintail"], "exp": now() + 300,
                           "email": "alice@example.com"})
    }

    #[test]
    fn a_signed_token_names_its_user() {
        let (key, jwks) = es256_key("k1");
        let (verifier, path) = verifier(&jwks);
        assert_eq!(
            verifier.user(&sign(&key, "k1", &claims())).unwrap(),
            "alice@example.com"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn wrong_tokens_are_refused_with_why() {
        let (key, jwks) = es256_key("k1");
        let (other, _) = es256_key("k1");
        let (verifier, path) = verifier(&jwks);
        let with = |change: &dyn Fn(&mut serde_json::Value)| {
            let mut claims = claims();
            change(&mut claims);
            verifier.user(&sign(&key, "k1", &claims)).unwrap_err()
        };
        assert!(with(&|c| c["iss"] = "https://evil.example".into()).contains("issuer"));
        assert!(with(&|c| c["aud"] = "other".into()).contains("audience"));
        assert!(with(&|c| c["exp"] = (now() - 60).into()).contains("expired"));
        assert!(with(&|c| c["nbf"] = (now() + 600).into()).contains("not valid yet"));
        assert!(with(&|c| drop(c.as_object_mut().unwrap().remove("exp"))).contains("no expiry"));
        assert!(with(&|c| drop(c.as_object_mut().unwrap().remove("email"))).contains("email"));
        // within the leeway, an expired token is still taken
        let mut claims = claims();
        claims["exp"] = (now() - 10).into();
        verifier.user(&sign(&key, "k1", &claims)).unwrap();

        // another key's signature, a token changed after signing, and unsigned or HMAC tokens
        assert!(
            verifier
                .user(&sign(&other, "k1", &self::claims()))
                .unwrap_err()
                .contains("signature")
        );
        let token = sign(&key, "k1", &self::claims());
        let mut parts: Vec<&str> = token.split('.').collect();
        let mut forged = self::claims();
        forged["email"] = "admin@example.com".into();
        let forged = URL_SAFE_NO_PAD.encode(forged.to_string());
        parts[1] = &forged;
        assert!(verifier.user(&parts.join(".")).unwrap_err().contains("signature"));
        for alg in ["none", "HS256"] {
            let header = URL_SAFE_NO_PAD.encode(format!(r#"{{"alg":"{alg}"}}"#));
            let token = format!("{header}.{}.", URL_SAFE_NO_PAD.encode(self::claims().to_string()));
            assert!(verifier.user(&token).unwrap_err().contains("not taken"), "{alg}");
        }
        assert!(verifier.user("abc").unwrap_err().contains("not a JWT"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_new_key_id_reads_the_keys_again() {
        let (old, jwks) = es256_key("old");
        let (verifier, path) = verifier(&jwks);
        let (new, new_jwks) = es256_key("new");
        std::fs::write(&path, new_jwks).unwrap();
        // read under RELOAD_EVERY ago: not read again yet
        assert!(verifier.user(&sign(&new, "new", &claims())).is_err());
        lock(&verifier.keys).read = Instant::now() - RELOAD_EVERY;
        assert_eq!(
            verifier.user(&sign(&new, "new", &claims())).unwrap(),
            "alice@example.com"
        );
        assert!(
            verifier.user(&sign(&old, "old", &claims())).is_err(),
            "the old key is gone"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rsa_keys_verify_rs256() {
        // RFC 7515 appendix A.2: an RS256 JWS and its key (the example's claims are not checked here)
        let jwks = r#"{"keys":[{"kty":"RSA",
            "n":"ofgWCuLjybRlzo0tZWJjNiuSfb4p4fAkd_wWJcyQoTbji9k0l8W26mPddxHmfHQp-Vaw-4qPCJrcS2mJPMEzP1Pt0Bm4d4QlL-yRT-SFd2lZS-pCgNMsD1W_YpRPEwOWvG6b32690r2jZ47soMZo9wGzjb_7OMg0LOL-bSf63kpaSHSXndS5z5rexMdbBYUsLA9e-KXBdQOS-UTo7WTBEMa2R2CapHg665xsmtdVMTBQY4uDZlxvb3qCo5ZwKh9kG4LT6_I5IhlJH7aGhyxXFvUK-DWNmoudF8NAco9_h9iaGNj8q2ethFkMLs91kzk2PAcDTW9gb54h4FRWyuXpoQ",
            "e":"AQAB"}]}"#;
        let token = "eyJhbGciOiJSUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ.cC4hiUPoj9Eetdgtv3hF80EGrhuB__dzERat0XF9g2VtQgr9PJbu3XOiZj5RZmh7AAuHIm4Bh-0Qc_lF5YKt_O8W2Fp5jujGbds9uJdbF9CUAr7t1dnZcAcQjbKBYNX4BAynRFdiuB--f_nZLgrnbyTyWzO75vRK5h6xBArLIARNPvkSjtQBMHlb1L07Qe7K0GarZRmB_eSN9383LcOLn6_dO--xi12jzDwusC-eOkHWEsqtFZESc6BfI7noOPqvhJ1phCnvWh6IeYI2w9QOYEUipUTI8np6LbgGY9Fs98rqVt5AXLIhWkWywlVmtVrBp0igcN_IoypGlUPQGe77Rw";
        let keys = parse_keys(jwks).unwrap();
        let message = &token.as_bytes()[..token.rfind('.').unwrap()];
        let signature = URL_SAFE_NO_PAD.decode(token.rsplit('.').next().unwrap()).unwrap();
        assert!(keys[0].verifies("RS256", message, &signature));
        assert!(!keys[0].verifies("RS256", b"something else", &signature));
        assert!(!keys[0].verifies("ES256", message, &signature));
    }
}

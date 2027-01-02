//! The few certificates and requests that the page on the internet needs, written by hand in DER.
//!
//! They always have the same shape: one name, one P-256 key. That is not worth a library.

use std::net::IpAddr;

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, NaiveDateTime, Utc};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};

use super::Name;

const INTEGER: u8 = 0x02;
const BITS: u8 = 0x03;
const BYTES: u8 = 0x04;
const OBJECT: u8 = 0x06;
const TEXT: u8 = 0x0c;
const TIME: u8 = 0x17;
const LONG_TIME: u8 = 0x18;
const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;

/// ecPublicKey with the curve P-256
const KEY_KIND: &[u8] = &[
    0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d,
    0x03, 0x01, 0x07,
];
/// ecdsa-with-SHA256
const SIGNED_WITH: &[u8] = &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
/// extensionRequest
const ASKS_FOR: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x0e];
/// commonName
const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
/// subjectAltName
const ALSO_NAMED: &[u8] = &[0x55, 0x1d, 0x11];
/// acmeIdentifier, RFC 8737
const PROOF: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x01, 0x1f];

fn part(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let length: usize = parts.iter().map(|part| part.len()).sum();
    let mut out = vec![tag];
    if length < 0x80 {
        out.push(length as u8);
    } else {
        let bytes = length.to_be_bytes();
        let bytes = &bytes[bytes.iter().take_while(|b| **b == 0).count()..];
        out.push(0x80 | bytes.len() as u8);
        out.extend(bytes);
    }
    for part in parts {
        out.extend(*part);
    }
    out
}

/// A new key in the form in which it is kept.
pub(super) fn new_key() -> Result<Vec<u8>> {
    let random = SystemRandom::new();
    let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &random);
    let key = key.map_err(|_| anyhow!("No key could be made."))?;
    Ok(key.as_ref().to_vec())
}

fn key_of(kept: &[u8]) -> Result<EcdsaKeyPair> {
    let random = SystemRandom::new();
    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, kept, &random)
        .map_err(|why| anyhow!("The key cannot be used: {why}"))
}

/// The public half of a key, as it stands in a certificate.
pub(super) fn public_half(kept_key: &[u8]) -> Result<Vec<u8>> {
    Ok(key_of(kept_key)?.public_key().as_ref().to_vec())
}

/// What is signed, with the signature behind it.
fn signed(content: &[u8], key: &EcdsaKeyPair) -> Result<Vec<u8>> {
    let signature = key.sign(&SystemRandom::new(), content);
    let signature = signature.map_err(|_| anyhow!("Nothing could be signed."))?;
    Ok(part(
        SEQUENCE,
        &[
            content,
            &part(SEQUENCE, &[SIGNED_WITH]),
            &part(BITS, &[&[0], signature.as_ref()]),
        ],
    ))
}

fn public_key(half: &[u8]) -> Vec<u8> {
    let point = part(BITS, &[&[0], half]);
    part(SEQUENCE, &[&part(SEQUENCE, &[KEY_KIND]), &point])
}

fn also_named(name: &Name) -> Vec<u8> {
    let name = match name {
        Name::Ip(IpAddr::V4(ip)) => part(0x87, &[&ip.octets()]),
        Name::Ip(IpAddr::V6(ip)) => part(0x87, &[&ip.octets()]),
        Name::Dns(name) => part(0x82, &[name.as_bytes()]),
    };
    part(
        SEQUENCE,
        &[
            &part(OBJECT, &[ALSO_NAMED]),
            &part(BYTES, &[&part(SEQUENCE, &[&name])]),
        ],
    )
}

/// The request for a certificate for this name and key.
pub(super) fn request(name: &Name, kept_key: &[u8]) -> Result<Vec<u8>> {
    let key = key_of(kept_key)?;
    let extensions = part(SEQUENCE, &[&also_named(name)]);
    let asks_for = part(
        SEQUENCE,
        &[&part(OBJECT, &[ASKS_FOR]), &part(SET, &[&extensions])],
    );
    let content = part(
        SEQUENCE,
        &[
            &part(INTEGER, &[&[0]]),
            // An address as the subject is refused.
            &part(SEQUENCE, &[]),
            &public_key(key.public_key().as_ref()),
            &part(0xa0, &[&asks_for]),
        ],
    );
    signed(&content, &key)
}

fn time(at: DateTime<Utc>) -> Vec<u8> {
    part(
        LONG_TIME,
        &[at.format("%Y%m%d%H%M%SZ").to_string().as_bytes()],
    )
}

/// What a certificate says, apart from who signs it.
pub(super) struct Says<'a> {
    pub(super) name: &'a Name,
    /// The public half of its key.
    pub(super) half: &'a [u8],
    pub(super) from: DateTime<Utc>,
    pub(super) until: DateTime<Utc>,
    /// Answers the question who owns the name, see RFC 8737.
    pub(super) proof: Option<[u8; 32]>,
}

/// What a certificate for this server is called, and who signs it when it does that itself.
pub(super) const OURS: &str = "Mirk";

/// A certificate that `signer` signs with its key, as that is kept.
pub(super) fn certificate(says: &Says, signer: &str, signer_key: &[u8]) -> Result<Vec<u8>> {
    let called = |name: &str| {
        let name = part(
            SEQUENCE,
            &[
                &part(OBJECT, &[COMMON_NAME]),
                &part(TEXT, &[name.as_bytes()]),
            ],
        );
        part(SEQUENCE, &[&part(SET, &[&name])])
    };
    let mut number = [0_u8; 16];
    let random = SystemRandom::new();
    random
        .fill(&mut number)
        .map_err(|_| anyhow!("There are no random numbers."))?;
    // It has to be positive, and written as short as possible.
    number[0] = number[0] & 0x7f | 0x40;
    let mut extensions = also_named(says.name);
    if let Some(proof) = says.proof {
        extensions.extend(part(
            SEQUENCE,
            &[
                &part(OBJECT, &[PROOF]),
                &[0x01, 0x01, 0xff],
                &part(BYTES, &[&part(BYTES, &[&proof])]),
            ],
        ));
    }
    let content = part(
        SEQUENCE,
        &[
            &part(0xa0, &[&part(INTEGER, &[&[2]])]),
            &part(INTEGER, &[&number]),
            &part(SEQUENCE, &[SIGNED_WITH]),
            &called(signer),
            &part(SEQUENCE, &[&time(says.from), &time(says.until)]),
            &called(OURS),
            &public_key(says.half),
            &part(0xa3, &[&part(SEQUENCE, &[&extensions])]),
        ],
    );
    signed(&content, &key_of(signer_key)?)
}

/// Takes the next part: its tag, its content, and what follows.
fn next(from: &[u8]) -> Result<(u8, &[u8], &[u8])> {
    let cut = || anyhow!("The certificate ends too early.");
    let (&tag, rest) = from.split_first().ok_or_else(cut)?;
    let (&first, mut rest) = rest.split_first().ok_or_else(cut)?;
    let mut length = usize::from(first);
    if first >= 0x80 {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 || rest.len() < count {
            bail!("The certificate has a length that cannot be read.");
        }
        length = rest[..count]
            .iter()
            .fold(0, |all, byte| all << 8 | usize::from(*byte));
        rest = &rest[count..];
    }
    if rest.len() < length {
        return Err(cut());
    }
    let (content, rest) = rest.split_at(length);
    Ok((tag, content, rest))
}

/// From when and until when a certificate is good, in seconds since 1970.
pub(super) fn valid_between(certificate: &[u8]) -> Result<(i64, i64)> {
    let (_, all, _) = next(certificate)?;
    let (_, mut rest, _) = next(all)?;
    // the version, which is left out in the oldest ones
    if rest.first() == Some(&0xa0) {
        rest = next(rest)?.2;
    }
    // the number, how it is signed, and by whom
    for _ in 0..3 {
        rest = next(rest)?.2;
    }
    let (_, times, _) = next(rest)?;
    let read = |from| -> Result<(i64, &[u8])> {
        let (tag, text, rest) = next(from)?;
        let text = std::str::from_utf8(text)?;
        let full = match tag {
            // Years from 50 on belong to the last century.
            TIME if text.as_bytes().first() >= Some(&b'5') => format!("19{text}"),
            TIME => format!("20{text}"),
            LONG_TIME => text.to_string(),
            _ => bail!("The certificate has no time."),
        };
        let at = NaiveDateTime::parse_from_str(&full, "%Y%m%d%H%M%SZ")?;
        Ok((at.and_utc().timestamp(), rest))
    };
    let (from, rest) = read(times)?;
    Ok((from, read(rest)?.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1};

    fn ip(text: &str) -> Name {
        Name::Ip(text.parse().unwrap())
    }

    /// What is signed, and whether the key did it.
    fn checked<'a>(signed: &'a [u8], by: &[u8]) -> &'a [u8] {
        let (tag, all, rest) = next(signed).unwrap();
        assert_eq!((tag, rest.len()), (SEQUENCE, 0));
        let (_, _, behind) = next(all).unwrap();
        let content = &all[..all.len() - behind.len()];
        let (_, how, behind) = next(behind).unwrap();
        assert_eq!(how, SIGNED_WITH);
        let (tag, signature, rest) = next(behind).unwrap();
        assert_eq!((tag, signature[0], rest.len()), (BITS, 0, 0));
        let key = key_of(by).unwrap();
        let key = UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, key.public_key().as_ref());
        key.verify(content, &signature[1..])
            .expect("the key signed this");
        content
    }

    #[test]
    fn a_request_names_the_address_and_nothing_else() {
        let key = new_key().unwrap();
        let point = public_half(&key).unwrap();
        assert_eq!((point.len(), point[0]), (65, 4));
        // As OpenSSL reads and writes it.
        let start = |length: u8| {
            let start = [0x30, 0x81, length, 2, 1, 0, 0x30, 0, 0x30, 0x59, 0x30, 0x13];
            [&start[..], KEY_KIND, &[3, 0x42, 0], &point].concat()
        };

        let asked = request(&ip("203.0.113.7"), &key).unwrap();
        let end = [
            &[0xa0, 0x22, 0x30, 0x20, 6, 9],
            ASKS_FOR,
            &[0x31, 0x13, 0x30, 0x11, 0x30, 0x0f, 6, 3, 0x55, 0x1d, 0x11],
            &[4, 8, 0x30, 6, 0x87, 4, 203, 0, 113, 7],
        ];
        assert_eq!(
            checked(&asked, &key),
            [start(0x84), end.concat()].concat(),
            "an address of the fourth version"
        );

        let asked = request(&ip("2001:db8::7"), &key).unwrap();
        let end = [
            &[0xa0, 0x2e, 0x30, 0x2c, 6, 9],
            ASKS_FOR,
            &[0x31, 0x1f, 0x30, 0x1d, 0x30, 0x1b, 6, 3, 0x55, 0x1d, 0x11],
            &[4, 0x14, 0x30, 0x12, 0x87, 16, 0x20, 1, 0x0d, 0xb8],
            &[0; 11],
            &[7],
        ];
        assert_eq!(
            checked(&asked, &key),
            [start(0x90), end.concat()].concat(),
            "an address of the sixth version"
        );

        let asked = request(&Name::Dns("mirk.example.org".into()), &key).unwrap();
        let asked = checked(&asked, &key);
        assert!(asked.ends_with(b"\x82\x10mirk.example.org"));
    }

    #[test]
    fn a_certificate_says_what_it_proves_and_until_when() {
        let key = new_key().unwrap();
        let half = public_half(&key).unwrap();
        let from = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let until = from + TimeDelta::hours(160);
        let name = ip("203.0.113.7");
        let says = Says {
            name: &name,
            half: &half,
            from,
            until,
            proof: Some([9; 32]),
        };
        let made = certificate(&says, OURS, &key).unwrap();
        let content = checked(&made, &key);
        let proof = [
            &[0x30, 0x31, 6, 8],
            PROOF,
            &[1, 1, 0xff, 4, 0x22, 4, 0x20],
            &[9; 32],
        ];
        assert!(content.ends_with(&proof.concat()));
        assert_eq!(
            valid_between(&made).unwrap(),
            (from.timestamp(), until.timestamp())
        );

        // Signed by somebody else, and without a proof.
        let other = new_key().unwrap();
        let says = Says {
            proof: None,
            ..says
        };
        let made = certificate(&says, "Test", &other).unwrap();
        let content = checked(&made, &other);
        assert!(content.ends_with(&[0x87, 4, 203, 0, 113, 7]));
    }

    #[test]
    fn what_is_no_certificate_is_refused() {
        let key = new_key().unwrap();
        let name = ip("203.0.113.7");
        let says = Says {
            name: &name,
            half: &public_half(&key).unwrap(),
            from: DateTime::from_timestamp(0, 0).unwrap(),
            until: DateTime::from_timestamp(1, 0).unwrap(),
            proof: None,
        };
        let made = certificate(&says, OURS, &key).unwrap();
        for length in 0..made.len() {
            assert!(valid_between(&made[..length]).is_err(), "{length}");
        }
        assert!(valid_between(b"-----BEGIN").is_err());
        assert!(valid_between(&[0x30, 0x84, 0xff, 0xff, 0xff, 0xff]).is_err());
        assert!(valid_between(&[0x30, 0x80]).is_err());
    }

    #[test]
    fn a_short_year_is_read_as_it_is_meant() {
        let text = |text: &str| part(TIME, &[text.as_bytes()]);
        let with = |from: &str, until: &str| {
            let times = part(SEQUENCE, &[&text(from), &text(until)]);
            let inner = part(
                SEQUENCE,
                &[
                    &part(INTEGER, &[&[1]]),
                    &part(SEQUENCE, &[]),
                    &part(SEQUENCE, &[]),
                    &times,
                ],
            );
            valid_between(&part(SEQUENCE, &[&inner]))
        };
        assert_eq!(
            with("700101000000Z", "270102030405Z").unwrap(),
            (0, 1_798_859_045)
        );
        assert!(with("700101000000Z", "271302030405Z").is_err());
    }
}

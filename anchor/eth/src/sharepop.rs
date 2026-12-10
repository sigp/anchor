//! Validator registration proof of possession. The proof layout appends one signature per
//! operator to the legacy shares field. Both layouts retain the validator signature and
//! threshold reconstruction checks.

use alloy::primitives::{Address, B256, Keccak256, keccak256};
use bls::{PublicKeyBytes, impls::blst::DST};
use blst::{BLST_ERROR, min_pk};
use ssv_types::{ClusterId, OperatorId, Share, validate_share_public_keys};

use crate::util::{
    BLS_SIGNATURE_LENGTH, legacy_shares_length, parse_shares, registration_message,
    verify_signature,
};

#[derive(Clone, Copy)]
pub(crate) struct ProofDomain {
    pub chain_id: u64,
    pub contract: Address,
}

impl ProofDomain {
    fn message(self, owner: &Address, nonce: u16, share: &Share) -> B256 {
        let mut hash = Keccak256::new();
        hash.update(b"SSV_SHARE_POP_V1");
        hash.update(self.chain_id.to_be_bytes());
        hash.update(self.contract.as_slice());
        hash.update(owner.as_slice());
        hash.update(nonce.to_be_bytes());
        hash.update(share.validator_pubkey.as_serialized());
        hash.update(share.share_pubkey.as_serialized());
        hash.update(share.operator_id.0.to_be_bytes());
        hash.update(keccak256(share.encrypted_private_key));
        hash.finalize()
    }
}

fn public_key(bytes: &PublicKeyBytes) -> Result<min_pk::PublicKey, String> {
    let bytes = bytes.as_serialized();
    let key = min_pk::PublicKey::key_validate(bytes).map_err(|e| format!("invalid G1: {e:?}"))?;
    if key.compress().as_slice() != bytes {
        return Err("non-canonical G1 encoding".into());
    }
    Ok(key)
}

fn signature(bytes: &[u8]) -> Result<min_pk::Signature, String> {
    // The true argument also rejects infinity. Both validate calls check subgroup membership.
    let sig =
        min_pk::Signature::sig_validate(bytes, true).map_err(|e| format!("invalid G2: {e:?}"))?;
    if sig.compress().as_slice() != bytes {
        return Err("non-canonical G2 encoding".into());
    }
    Ok(sig)
}

/// Both points have already passed the subgroup and nonidentity checks above. Use real BLST
/// even when a workspace spec-test build enables Lighthouse's fake_crypto feature.
fn verifies(key: &min_pk::PublicKey, sig: &min_pk::Signature, message: B256) -> bool {
    sig.verify(false, message.as_slice(), DST, &[], key, false) == BLST_ERROR::BLST_SUCCESS
}

/// Decode and verify all registration data before the caller queries share conflicts or writes
/// validator state. The caller has already validated the committee size.
pub(crate) fn read_registration(
    data: &[u8],
    operators: &[OperatorId],
    cluster: &ClusterId,
    validator: &PublicKeyBytes,
    owner: &Address,
    nonce: u16,
    domain: Option<ProofDomain>,
) -> Result<Vec<Share>, String> {
    let (legacy, proofs) = if domain.is_some() {
        let legacy_length = legacy_shares_length(operators.len());
        let expected = legacy_length + operators.len() * BLS_SIGNATURE_LENGTH;
        if data.len() != expected {
            return Err(format!(
                "Proof-bearing share data has invalid length: expected {expected}, got {}",
                data.len()
            ));
        }
        data.split_at(legacy_length)
    } else {
        (data, &[][..])
    };
    let (registration_sig, shares) = parse_shares(legacy, operators, cluster, validator)?;

    // Validate every encoding before the first pairing. Preserve the historical verification
    // rules verbatim when the proof format is inactive.
    let checked_proofs = if domain.is_some() {
        let validator_key = public_key(validator).map_err(|e| format!("validator key: {e}"))?;
        let registration_sig =
            signature(registration_sig).map_err(|e| format!("registration signature: {e}"))?;
        let checked = shares
            .iter()
            .zip(proofs.as_chunks::<BLS_SIGNATURE_LENGTH>().0)
            .map(|(share, proof)| {
                let key = public_key(&share.share_pubkey)
                    .map_err(|e| format!("operator {} share key: {e}", share.operator_id))?;
                let proof = signature(proof)
                    .map_err(|e| format!("operator {} proof: {e}", share.operator_id))?;
                Ok((key, proof))
            })
            .collect::<Result<Vec<_>, String>>()?;
        if !verifies(
            &validator_key,
            &registration_sig,
            registration_message(owner, nonce),
        ) {
            return Err("Signature verification failed".into());
        }
        checked
    } else {
        if !verify_signature(registration_sig, nonce, owner, validator) {
            return Err("Signature verification failed".into());
        }
        Vec::new()
    };

    let share_keys: Vec<_> = shares
        .iter()
        .map(|s| (s.operator_id, s.share_pubkey))
        .collect();
    validate_share_public_keys(validator, &share_keys)
        .map_err(|e| format!("Invalid share public keys: {e}"))?;

    if let Some(domain) = domain {
        for (share, (key, proof)) in shares.iter().zip(checked_proofs) {
            if !verifies(&key, &proof, domain.message(owner, nonce, share)) {
                return Err(format!(
                    "Share proof verification failed for operator {}",
                    share.operator_id
                ));
            }
        }
    }
    Ok(shares)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_six_upstream_share_proofs() {
        // Public inputs and expected results from eth/sharepop/testdata/vectors.json.
        let cases: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../tests/fixtures/share_proofs.json")).unwrap();
        assert_eq!(cases.len(), 6);
        for case in cases {
            let field = |name: &str| case[name].as_str().unwrap();
            let bytes = |name: &str| hex::decode(field(name).trim_start_matches("0x")).unwrap();
            let domain = ProofDomain {
                chain_id: case["chain_id"].as_u64().unwrap(),
                contract: field("contract").parse().unwrap(),
            };
            let owner = field("owner").parse().unwrap();
            let nonce = u16::try_from(case["nonce"].as_u64().unwrap()).unwrap();
            let share = Share {
                cluster_id: ClusterId([0; 32]),
                validator_pubkey: PublicKeyBytes::deserialize(&bytes("validator_public_key"))
                    .unwrap(),
                share_pubkey: PublicKeyBytes::deserialize(&bytes("share_public_key")).unwrap(),
                operator_id: OperatorId(case["operator_id"].as_u64().unwrap()),
                encrypted_private_key: bytes("encrypted_key").try_into().unwrap(),
            };
            let message = domain.message(&owner, nonce, &share);
            assert_eq!(message.as_slice(), bytes("digest"), "{}", field("name"));
            public_key(&share.validator_pubkey).unwrap();
            let key = public_key(&share.share_pubkey).unwrap();
            let proof = signature(&bytes("signature")).unwrap();
            assert!(verifies(&key, &proof, message), "{}", field("name"));
            let next_nonce_message = domain.message(&owner, nonce.wrapping_add(1), &share);
            assert!(
                !verifies(&key, &proof, next_nonce_message),
                "{}",
                field("name")
            );
        }
    }

    #[test]
    fn matches_upstream_encoding_and_signature_verdicts() {
        // Go's encoding cases, both identity points, and its alternate signing conventions.
        let cases: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/share_proof_conformance.json"
        ))
        .unwrap();
        let encodings = cases["encodings"].as_object().unwrap();
        assert_eq!(encodings.len(), 15);
        for (name, case) in encodings {
            let encoded = hex::decode(case["encoding"].as_str().unwrap()).unwrap();
            let accepted = match encoded.len() {
                crate::util::BLS_PUBLIC_KEY_LENGTH => {
                    public_key(&PublicKeyBytes::deserialize(&encoded).unwrap()).is_ok()
                }
                BLS_SIGNATURE_LENGTH => signature(&encoded).is_ok(),
                length => panic!("unexpected {name} encoding length {length}"),
            };
            assert_eq!(accepted, case["accepted"].as_bool().unwrap(), "{name}");
        }

        let check = &cases["signature_check"];
        let bytes = |field: &str| hex::decode(check[field].as_str().unwrap()).unwrap();
        let key =
            public_key(&PublicKeyBytes::deserialize(&bytes("share_public_key")).unwrap()).unwrap();
        let digest = B256::from_slice(&bytes("digest"));
        let control = signature(&bytes("valid_signature")).unwrap();
        assert!(verifies(&key, &control, digest));

        let wrong_signatures = check["wrong_signatures"].as_object().unwrap();
        assert_eq!(wrong_signatures.len(), 3);
        for (name, encoded) in wrong_signatures {
            let sig = signature(&hex::decode(encoded.as_str().unwrap()).unwrap()).unwrap();
            assert!(!verifies(&key, &sig, digest), "{name}");
        }
    }

    #[test]
    fn reader_checks_registration_signature_and_proof_order() {
        let captured = include_str!("../tests/fixtures/registrations.tsv")
            .lines()
            .find(|row| row.ends_with("\tpop_at_the_fork"))
            .unwrap();
        let [owner, ids, validator, data, _, _]: [&str; 6] =
            captured.split('\t').collect::<Vec<_>>().try_into().unwrap();
        let owner = owner.parse().unwrap();
        let ids: Vec<_> = ids
            .split(',')
            .map(|id| OperatorId(id.parse().unwrap()))
            .collect();
        let validator = PublicKeyBytes::deserialize(&hex::decode(validator).unwrap()).unwrap();
        let data = hex::decode(data).unwrap();
        let domain = ProofDomain {
            chain_id: 1337,
            contract: "0xBFfF570853d97636b78ebf262af953308924D3D8"
                .parse()
                .unwrap(),
        };
        let cluster = ClusterId([0; 32]);
        let read = |data: &[u8]| {
            read_registration(data, &ids, &cluster, &validator, &owner, 0, Some(domain))
        };
        assert_eq!(read(&data).unwrap().len(), ids.len());

        // A share signature is well formed, but does not sign the registration. All share proofs
        // are unchanged, so skipping the registration signature check would accept this case.
        let proof_start = legacy_shares_length(ids.len());
        let mut other_signature = data.clone();
        other_signature[..BLS_SIGNATURE_LENGTH]
            .copy_from_slice(&data[proof_start..proof_start + BLS_SIGNATURE_LENGTH]);
        assert_eq!(
            read(&other_signature).unwrap_err(),
            "Signature verification failed"
        );

        let mut swapped = data;
        let (first, remaining) = swapped[proof_start..].split_at_mut(BLS_SIGNATURE_LENGTH);
        first.swap_with_slice(&mut remaining[..BLS_SIGNATURE_LENGTH]);
        assert!(read(&swapped).is_err());
    }
}

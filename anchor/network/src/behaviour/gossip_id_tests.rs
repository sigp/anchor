use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use libp2p::PeerId;

use super::{Duration, gossip_message_id_fn, gossipsub};

const V1: &str = "a38a671605aade2900000000";
const ALAN_TOPIC: &str = "ssv.v2.42";
const ALAN_V2: &str = "59b035414a95783d55f13846b194abaecc79f595";
const BOOLE_TOPIC: &str = "/ssv/mainnet/boole/42";
const BOOLE_V2: &str = "204b68eac3bc338a54cd42f8c2659212ef3f7730";
const LARGE_PAYLOAD_TOPIC: &str = "/ssv/hoodi/boole/127";
const LARGE_PAYLOAD_LEN: usize = 1024;
const LARGE_PAYLOAD_V2: &str = "e4c8fe13463a818eb9188599a111f9387937c585";
const EMPTY_TOPIC_V2: &str = "d7da690c262d54a3ec4f800bcbafeba96a5b1317";

fn message(topic: &str, data: Vec<u8>) -> gossipsub::Message {
    gossipsub::Message {
        source: Some(PeerId::random()),
        data,
        sequence_number: Some(1),
        topic: gossipsub::IdentTopic::new(topic).hash(),
    }
}

fn ordinary_message(topic: &str) -> gossipsub::Message {
    message(topic, b"ssv msg-id golden payload".to_vec())
}

fn reference_id(id_hex: &str) -> gossipsub::MessageId {
    gossipsub::MessageId::from(hex::decode(id_hex).expect("valid Go reference vector"))
}

#[test]
fn gossip_message_id_matches_go_vectors_for_both_topic_formats() {
    // ssvlabs/ssv#3254's ordinary golden payload has a single v1 ID and one v2 ID per topic.
    let v1 = gossip_message_id_fn(None, || Duration::from_secs(1));
    let v2 = gossip_message_id_fn(Some(Duration::ZERO), || Duration::ZERO);

    for (topic, expected_v2) in [(ALAN_TOPIC, ALAN_V2), (BOOLE_TOPIC, BOOLE_V2)] {
        let message = ordinary_message(topic);
        assert_eq!(v1(&message), reference_id(V1));
        assert_eq!(v2(&message), reference_id(expected_v2));
    }
}

#[test]
fn gossip_message_id_matches_go_vectors_for_a_large_payload_and_an_empty_topic() {
    // ssvlabs/ssv#3254 covers a 1024-byte repeating payload and an empty topic.
    let v2 = gossip_message_id_fn(Some(Duration::ZERO), || Duration::ZERO);
    let large_payload = (0..=u8::MAX).cycle().take(LARGE_PAYLOAD_LEN).collect();

    for (topic, data, expected_v2) in [
        (LARGE_PAYLOAD_TOPIC, large_payload, LARGE_PAYLOAD_V2),
        ("", b"x".to_vec(), EMPTY_TOPIC_V2),
    ] {
        assert_eq!(v2(&message(topic, data)), reference_id(expected_v2));
    }
}

#[test]
fn gossip_message_id_empty_payload_precedes_the_author_check_in_both_versions() {
    for activation in [None, Some(Duration::ZERO)] {
        let callback = gossip_message_id_fn(activation, || Duration::ZERO);
        let mut message = message(ALAN_TOPIC, Vec::new());
        for source in [None, Some(PeerId::random())] {
            message.source = source;
            assert_eq!(
                callback(&message),
                gossipsub::MessageId::from("invalid:empty")
            );
        }
    }
}

#[test]
fn gossip_message_id_only_requires_an_author_for_nonempty_v1() {
    let v1 = gossip_message_id_fn(None, || Duration::ZERO);
    let v2 = gossip_message_id_fn(Some(Duration::ZERO), || Duration::ZERO);
    let mut message = ordinary_message(ALAN_TOPIC);
    assert_eq!(v1(&message), reference_id(V1));
    assert_eq!(v2(&message), reference_id(ALAN_V2));
    message.source = None;
    assert_eq!(
        v1(&message),
        gossipsub::MessageId::from("invalid:peer_id_error")
    );
    assert_eq!(v2(&message), reference_id(ALAN_V2));
}

#[test]
fn gossip_message_id_uses_the_current_wall_time_for_each_message() {
    let activation_ns = 1_000_000_000;
    let activation = Some(Duration::from_nanos(activation_ns));
    let clock_ns = Arc::new(AtomicU64::new(activation_ns - 1));
    let message = ordinary_message(ALAN_TOPIC);
    let make_callback = || {
        let clock_ns = Arc::clone(&clock_ns);
        gossip_message_id_fn(activation, move || {
            Duration::from_nanos(clock_ns.load(Ordering::Relaxed))
        })
    };

    let callback = make_callback();
    assert_eq!(callback(&message), reference_id(V1));

    clock_ns.store(activation_ns, Ordering::Relaxed);
    assert_eq!(callback(&message), reference_id(ALAN_V2));

    clock_ns.store(activation_ns + 1, Ordering::Relaxed);
    assert_eq!(callback(&message), reference_id(ALAN_V2));
    assert_eq!(make_callback()(&message), reference_id(ALAN_V2));

    clock_ns.store(activation_ns - 1, Ordering::Relaxed);
    assert_eq!(callback(&message), reference_id(V1));
}

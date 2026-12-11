use client_core::Client;
use protocol::voice::{
    Direction, FRAME_SAMPLES, MEDIA_TIMESTAMP_ORIGIN, PacketKind, VoiceHeader, has_media_clock,
    media_sequence,
};

#[test]
fn probes_and_keepalives_use_distinct_crypto_sequences_without_advancing_media() {
    let mut client = Client::new();
    let mut buf = [0; 256];
    let first = client.encode_voice(b"audio", &mut buf).unwrap();
    let first = open_header(&client, &mut buf[..first]);
    let probe = client.encode_probe(123, &mut buf).unwrap();
    let probe = open_header(&client, &mut buf[..probe]);
    let keepalive = client.encode_silence(&mut buf).unwrap();
    let keepalive = open_header(&client, &mut buf[..keepalive]);
    let second = client
        .encode_voice_with_red(b"next", b"audio", &mut buf)
        .unwrap();
    let second = open_header(&client, &mut buf[..second]);

    assert_eq!(
        [first.seq, probe.seq, keepalive.seq, second.seq],
        [0, 1, 2, 3]
    );
    assert_eq!(probe.kind(), PacketKind::Probe);
    assert_eq!(keepalive.kind(), PacketKind::Silence);
    assert_eq!(first.timestamp, MEDIA_TIMESTAMP_ORIGIN);
    assert_eq!(second.timestamp - first.timestamp, FRAME_SAMPLES);
    assert_eq!(keepalive.timestamp, second.timestamp);
    assert_eq!(media_sequence(first.seq, first.timestamp), 0);
    assert_eq!(media_sequence(second.seq, second.timestamp), 1);
}

fn open_header(client: &Client, wire: &mut [u8]) -> VoiceHeader {
    *transport::open_packet(&client.keys().c2s, wire, Direction::ClientToServer)
        .unwrap()
        .header()
}

#[test]
fn media_ordinals_survive_both_timestamp_and_jitter_sequence_wraparound() {
    let timestamp_wrap = u32::MAX / FRAME_SAMPLES;
    for index in [
        65_535,
        65_536,
        timestamp_wrap,
        timestamp_wrap + 1,
        timestamp_wrap + 2,
    ] {
        let tick = |frame: u32| frame.wrapping_mul(FRAME_SAMPLES);
        let new = tick(index).wrapping_add(MEDIA_TIMESTAMP_ORIGIN);
        let old = tick(index);
        assert!(has_media_clock(new));
        assert!(!has_media_clock(old));
        assert_eq!(media_sequence(42, new), index as u16);
        assert_eq!(media_sequence(index, old), index as u16);
    }
}

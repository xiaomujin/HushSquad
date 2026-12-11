//! 每个说话人的接收轨。把线上的媒体时钟换成抖动缓冲使用的 16 位序号。

use audio_core::receive::{IncomingPacket, PacketSender, PcmReceiver, ReceivePath};
use protocol::voice::{has_media_clock, media_sequence};

pub(crate) struct ReceiveTrack {
    tx: PacketSender,
    pub(crate) path: ReceivePath,
}

impl ReceiveTrack {
    pub(crate) fn new(
        sender_id: u32,
        packet_capacity: usize,
        pcm_frames: usize,
    ) -> Result<(Self, PcmReceiver), String> {
        let (tx, path, pcm) = ReceivePath::new(sender_id, packet_capacity, pcm_frames)?;
        Ok((Self { tx, path }, pcm))
    }

    pub(crate) fn send(&mut self, mut packet: IncomingPacket) -> bool {
        packet.seq = media_sequence(u32::from(packet.seq), packet.timestamp);
        self.tx
            .send_with_media_clock(packet, has_media_clock(packet.timestamp))
    }
}

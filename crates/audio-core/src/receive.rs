//! 接收路径（P4-2）：网络侧塞包 → 抖动缓冲解码 → 音频侧取 PCM。
//!
//! # 为什么分成「tick / pull」两半
//!
//! `neteq` 的接口（`AudioDecoder::decode -> Vec<f32>`、`AudioFrame { samples: Vec<f32> }`）**每包
//! 都会分配**，见模块 [`crate::jitter`] 的文档。而 audio-core 的热路径纪律是零分配。两者的
//! 调和办法不是改 neteq，而是**把分配关在另一个线程里**：
//!
//! ```text
//! 网络线程 ──packets(rtrb)──▶ [ReceivePath::tick]  ← 会分配，10 ms 一次
//!                                   │
//!                                   └──pcm(rtrb)──▶ 音频回调 [pull_frame] ← 零分配
//! ```
//!
//! 于是音频线程只做两件事：`rtrb` 出队、混音（P4-5）。线程本身归 P5 的网络循环所有——这里
//! 只提供**可同步测试**的 `tick`，不擅自起线程：没有真实网络源时，多一个线程只是多一份不可
//! 复现的行为。测试里直接调 `tick()`，行为完全确定。
//!
//! # 每个发送方一个实例
//!
//! v1 的 `ReceivePath` 只认**一个** `sender`，多个发送方就建多个实例、各自一条 `pcm` 环，
//! 混音在 P4-5 做。这样「按人音量/静音/独听」才有地方挂——它们是混音**前**的独立增益。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use rtrb::{Consumer, Producer, RingBuffer};

use crate::codec::MAX_PACKET_BYTES;
use crate::drift::{DriftConfig, DriftControl, DriftStats, MAX_OUTPUT_SAMPLES, PullPlan};
use crate::jitter::{JitterBuffer, JitterStats};
use crate::{FRAME_SAMPLES, Frame};

/// 一个入站包（固定大小，环里不分配）。
///
/// 序列号与时间戳是**载荷的一部分**，不是缓冲自己编的：丢包只能靠序号空洞被发现，
/// 见 [`crate::jitter::JitterBuffer::push`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IncomingPacket {
    /// 发送方标识（v1 用 ssrc）。
    pub sender: u32,
    /// RTP 序列号（16 位回绕）。
    pub seq: u16,
    /// RTP 时间戳（48 kHz 样本，每帧 +480）。
    pub timestamp: u32,
    /// 有效载荷长度。
    pub len: u16,
    /// 载荷本体（Opus 包）。
    pub payload: [u8; MAX_PACKET_BYTES],
}

impl IncomingPacket {
    /// 从切片构造，超长会被截断（Opus 包不会超过 400 字节，截断只是防御）。
    #[must_use]
    pub fn new(sender: u32, seq: u16, timestamp: u32, payload: &[u8]) -> Self {
        let mut buf = [0_u8; MAX_PACKET_BYTES];
        let len = payload.len().min(MAX_PACKET_BYTES);
        buf[..len].copy_from_slice(&payload[..len]);
        Self {
            sender,
            seq,
            timestamp,
            len: len as u16,
            payload: buf,
        }
    }

    /// 有效载荷。
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.payload[..usize::from(self.len)]
    }
}

// 128 positions bound both memory and the late-arrival correction window.
#[derive(Default)]
struct Ingress {
    highest: Option<u16>,
    seen: u128,
    span: u32,
    advanced: u64,
    lost: u64,
    received: u64,
    dropped_full: u64,
    independent_clock: bool,
}

impl Ingress {
    fn note_seq(&mut self, seq: u16, voice: bool) {
        let Some(highest) = self.highest else {
            self.highest = Some(seq);
            self.seen = 1;
            self.span = 1;
            return;
        };
        let ahead = seq.wrapping_sub(highest);
        if ahead != 0 && ahead < 0x8000 {
            self.highest = Some(seq);
            self.advanced += u64::from(ahead);
            self.seen = self.seen.checked_shl(u32::from(ahead)).unwrap_or(0);
            self.span = (self.span + u32::from(ahead)).min(u128::BITS);
            if voice {
                self.lost += u64::from(ahead - 1);
                self.seen |= 1;
            } else {
                // 旧端保活之前的未知区间可能是静默，跳过该区间的丢包估计。
                self.seen |= !u128::MAX.checked_shl(u32::from(ahead)).unwrap_or(0);
            }
        } else {
            let behind = u32::from(highest.wrapping_sub(seq));
            if behind < self.span {
                let bit = 1_u128 << behind;
                if self.seen & bit == 0 {
                    self.seen |= bit;
                    self.lost -= 1;
                }
            }
        }
    }
}

fn ingress_lock(state: &Mutex<Ingress>) -> MutexGuard<'_, Ingress> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 网络线程侧：记录到达情况，再把包塞进环。
pub struct PacketSender {
    producer: Producer<IncomingPacket>,
    ingress: Arc<Mutex<Ingress>>,
    sender: u32,
}

impl PacketSender {
    /// 投递一个使用传统序列号的包。环满时返回 `false` 并计入本地丢弃。
    pub fn send(&mut self, packet: IncomingPacket) -> bool {
        self.send_with_media_clock(packet, false)
    }

    /// 投递语音，调用方须先将独立媒体时间戳转成 [`IncomingPacket::seq`]。
    /// 状态仅由网络侧使用，音频回调不访问此锁。
    pub fn send_with_media_clock(
        &mut self,
        packet: IncomingPacket,
        independent_clock: bool,
    ) -> bool {
        if packet.sender != self.sender {
            return self.producer.push(packet).is_ok();
        }
        let mut ingress = ingress_lock(&self.ingress);
        ingress.independent_clock = independent_clock;
        ingress.note_seq(packet.seq, true);
        ingress.received += 1;
        if self.producer.push(packet).is_err() {
            ingress.dropped_full += 1;
            return false;
        }
        true
    }
}

/// 接收路径统计（工作线程侧）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReceiveStats {
    /// 交给本接收路径的语音包数，包括因本地环满而丢弃的包。
    pub packets_received: u64,
    /// 入抖动缓冲成功的包数。
    pub packets_in: u64,
    /// 入站包环已满而丢弃的包数。
    pub packets_dropped_full: u64,
    /// 抖动缓冲拒收的包数。
    pub packets_rejected: u64,
    /// 媒体序号空洞推断出的丢包数。最近 128 个序号内的重排序会修正此值。
    pub packets_lost: u64,
    /// PCM 消费端取不到完整帧的次数。无设备时指客户端的 PCM 消费端。
    pub pcm_underruns: u64,
    /// 抖动缓冲解码出的帧数。
    pub frames_decoded: u64,
    /// 抖动缓冲没给出帧（空缓冲 / 错误）的次数。
    pub frames_missing: u64,
    /// 抖动缓冲给出的帧长不是 480 的次数（时间伸缩会改变帧长，属正常但要能看见）。
    pub frames_off_size: u64,
    /// PCM 环满、丢掉的样本数（音频侧没跟上）。
    pub samples_dropped_full: u64,
}

/// 音频回调侧：只从环里取 PCM，零分配。
pub struct PcmReceiver {
    consumer: Consumer<f32>,
    underruns: Arc<AtomicU64>,
}

impl PcmReceiver {
    /// 取一帧。
    ///
    /// 环里不足一帧时填静音并返回 `false`（上层据此决定 PLC / 渐隐）。
    pub fn pull_frame(&mut self, out: &mut Frame) -> bool {
        let mut filled = 0;
        while filled < FRAME_SAMPLES {
            match self.consumer.pop() {
                Ok(sample) => {
                    out[filled] = sample;
                    filled += 1;
                }
                Err(_) => break,
            }
        }
        if filled == FRAME_SAMPLES {
            return true;
        }
        for sample in out.iter_mut().skip(filled) {
            *sample = 0.0;
        }
        self.underruns.fetch_add(1, Ordering::Relaxed);
        false
    }

    /// 下溢次数。
    #[must_use]
    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }
}

/// 接收路径。
pub struct ReceivePath {
    sender: u32,
    packets: Consumer<IncomingPacket>,
    pcm: Producer<f32>,
    buffer: JitterBuffer,
    /// 漂移补偿（P4-6）。默认开启：没有它，±100 ppm 就会把缓冲推出预算（C-30/C-31）。
    drift: DriftControl,
    stats: ReceiveStats,
    ingress: Arc<Mutex<Ingress>>,
    prev_advance: u64,
    pcm_underruns: Arc<AtomicU64>,
}

impl ReceivePath {
    /// 构造。`packet_capacity` 是入站包的环容量，`pcm_frames` 是 PCM 环能放多少帧（10 ms/帧）。
    ///
    /// PCM 环的深度直接等于**接收侧额外延迟**：4 帧 = 40 ms。别开太大，抖动缓冲已经在
    /// 自适应延迟了，再叠一层只是把总延迟推高。
    pub fn new(
        sender: u32,
        packet_capacity: usize,
        pcm_frames: usize,
    ) -> Result<(PacketSender, Self, PcmReceiver), String> {
        let buffer = JitterBuffer::new().map_err(|e| format!("构造抖动缓冲失败：{e}"))?;
        let (producer, packets) = RingBuffer::new(packet_capacity);
        let (pcm, consumer) = RingBuffer::new(pcm_frames * FRAME_SAMPLES);
        let ingress = Arc::new(Mutex::new(Ingress::default()));
        let pcm_underruns = Arc::new(AtomicU64::new(0));
        Ok((
            PacketSender {
                producer,
                ingress: Arc::clone(&ingress),
                sender,
            },
            Self {
                sender,
                packets,
                pcm,
                buffer,
                // **默认开启**：P4-6 在 ±100 ppm、4 小时虚拟时间上四条判据全绿（见 measurements
                // §3.4），且 0 ppm 下逐样本透明（0 丢 0 补）。没有它，±100 ppm 就会把缓冲推出
                // 预算（C-30/C-31）。
                drift: DriftControl::new(DriftConfig::default()),
                stats: ReceiveStats::default(),
                ingress,
                prev_advance: 0,
                pcm_underruns: Arc::clone(&pcm_underruns),
            },
            PcmReceiver {
                consumer,
                underruns: pcm_underruns,
            },
        ))
    }

    /// 换播放设备时，旧回调仍拥有原来的读端。换一条空环，保留解码、抖动缓冲和统计。
    #[must_use]
    pub fn replace_pcm_receiver(&mut self) -> PcmReceiver {
        let (producer, consumer) = RingBuffer::new(self.pcm.buffer().capacity());
        self.pcm = producer;
        PcmReceiver {
            consumer,
            underruns: Arc::clone(&self.pcm_underruns),
        }
    }

    /// 网络线程每 10 ms 调一次：把到齐的包塞进抖动缓冲，再从中取一帧写进 PCM 环。
    ///
    /// 会分配（neteq 解码），所以**不能在音频回调里调用**。
    pub fn tick(&mut self) {
        while let Ok(packet) = self.packets.pop() {
            if packet.sender != self.sender {
                continue;
            }
            if self
                .buffer
                .push(packet.seq, packet.timestamp, packet.as_slice())
                .is_ok()
            {
                self.stats.packets_in += 1;
            } else {
                self.stats.packets_rejected += 1;
            }
        }
        let advance = ingress_lock(&self.ingress).advanced;
        self.drift.note_seq_advance(advance - self.prev_advance);
        self.prev_advance = advance;

        // 漂移补偿（P4-6）：先看抖动缓冲有多深，决定本 tick 拉几帧。
        let plan = self.drift.begin_tick(self.buffer.stats().packets_queued);
        let pulls = match plan {
            PullPlan::Zero => 0,
            PullPlan::One => 1,
            PullPlan::Two => 2,
        };

        let mut staging = [0.0_f32; 2 * FRAME_SAMPLES];
        let mut staged = 0_usize;
        for _ in 0..pulls {
            match self.buffer.pull() {
                Ok(frame) => {
                    self.stats.frames_decoded += 1;
                    // 时间伸缩会改变帧长（加速时变短、合并时变长）。这里照单全收、只计数：
                    // PCM 环是**样本流**，`pull_frame` 永远取 480 个，帧边界不影响它。
                    if frame.samples.len() != FRAME_SAMPLES {
                        self.stats.frames_off_size += 1;
                    }
                    let room = staging.len() - staged;
                    let take = frame.samples.len().min(room);
                    staging[staged..staged + take].copy_from_slice(&frame.samples[..take]);
                    staged += take;
                }
                Err(_) => {
                    self.stats.frames_missing += 1;
                    break;
                }
            }
        }

        // 丢/补样本（可能补，所以输出缓冲要比两帧再宽一点）。
        let mut shaped = [0.0_f32; MAX_OUTPUT_SAMPLES];
        let len = self.drift.process(&staging[..staged], &mut shaped);
        for (index, sample) in shaped[..len].iter().enumerate() {
            // 环满时丢弃余下的全部新样本，保留已经排队的 PCM 时序。
            if self.pcm.push(*sample).is_err() {
                self.stats.samples_dropped_full += (len - index) as u64;
                break;
            }
        }
    }

    /// 旧发送端的保活标记占用其包序号，独立时钟发送端的标记只用于显示静默。
    pub fn note_keepalive(&mut self, seq: u16) {
        let mut ingress = ingress_lock(&self.ingress);
        if !ingress.independent_clock {
            ingress.note_seq(seq, false);
        }
    }

    /// 统计。
    #[must_use]
    pub fn stats(&self) -> ReceiveStats {
        let ingress = ingress_lock(&self.ingress);
        ReceiveStats {
            packets_received: ingress.received,
            packets_dropped_full: ingress.dropped_full,
            packets_lost: ingress.lost,
            pcm_underruns: self.pcm_underruns.load(Ordering::Relaxed),
            ..self.stats
        }
    }

    /// 抖动缓冲当前深度（毫秒）。
    #[must_use]
    pub fn buffered_ms(&self) -> u32 {
        self.buffer.buffered_ms()
    }

    /// 抖动缓冲当前深度（样本）。漂移长跑每 100 ms 采一次，用这个比毫秒细。
    #[must_use]
    pub fn buffered_samples(&self) -> u32 {
        self.buffer.buffered_samples()
    }

    /// 还排着队等解码的包数。漂移补偿用它当传感器（见 `JitterStats::packets_queued`）。
    #[must_use]
    pub fn queued_packets(&self) -> u32 {
        self.buffer.stats().packets_queued
    }

    /// 设置目标延迟的上下限（毫秒），返回实际生效的 `(下限, 上限)`。
    ///
    /// 不调这个，抖动缓冲会用 NetEQ 的默认目标延迟 **80 ms**——那是浏览器场景的调参，
    /// 而附录 A 第 9 行的预算是 L1 10–15 ms / L2 15–20 ms。
    pub fn set_delay_limits(&mut self, min_ms: u32, max_ms: u32) -> (u32, u32) {
        let max = self.buffer.set_maximum_delay(max_ms);
        let min = self.buffer.set_minimum_delay(min_ms);
        (min, max)
    }

    /// 抖动缓冲的目标延迟（毫秒），进测量报告用。
    #[must_use]
    pub fn target_delay_ms(&self) -> u32 {
        self.buffer.target_delay_ms()
    }

    /// 漂移补偿器的统计（P4-6）。
    #[must_use]
    pub fn drift_stats(&self) -> DriftStats {
        self.drift.stats()
    }

    /// 换一套漂移补偿配置（关掉就是完全直通，用于回归对照）。
    pub fn set_drift_config(&mut self, config: DriftConfig) {
        self.drift = DriftControl::new(config);
    }

    /// 量出来的时钟漂移（比值 − 1）。没攒够样本时返回 `None`（见 [`crate::drift::EPS_MIN_TICKS`]）。
    ///
    /// 「两端晶振差多少」以前只能靠 4 小时长跑推，现在一行就能看见；但分辨率是 `1/Δticks`，
    /// 所以短会话里它显示的是量化噪声，调用方要自己等得够久再显示。
    #[must_use]
    pub fn drift_estimate(&self) -> Option<f32> {
        self.drift.drift_estimate()
    }

    /// 抖动缓冲的累计统计（P4-4 漂移长跑用）。
    ///
    /// 含「被时间压缩/拉伸的样本数」——这是判断「漂移到底有没有被吸收」的唯一直接证据：
    /// 缓冲深度不变时，两者之差必须等于两端累计的样本数差，否则就是账没对上。
    #[must_use]
    pub fn jitter_stats(&self) -> JitterStats {
        self.buffer.stats()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AudioCodec, OpusCodec, SAMPLE_RATE};

    const SENDER: u32 = 7;

    fn tone(frame_index: usize) -> Frame {
        let mut frame: Frame = [0.0; FRAME_SAMPLES];
        for (n, sample) in frame.iter_mut().enumerate() {
            let t = (frame_index * FRAME_SAMPLES + n) as f32 / SAMPLE_RATE as f32;
            *sample = 0.5 * (2.0 * std::f32::consts::PI * 1_000.0 * t).sin();
        }
        frame
    }

    fn encode(codec: &mut OpusCodec, index: usize) -> Vec<u8> {
        let mut packet = [0_u8; MAX_PACKET_BYTES];
        let len = codec.encode(&tone(index), &mut packet);
        assert!(len > 0, "第 {index} 帧编码失败");
        packet[..len].to_vec()
    }

    #[test]
    fn switching_pcm_receiver_discards_old_audio_without_resetting_the_path() {
        let (_, mut path, mut old) = ReceivePath::new(SENDER, 16, 4).unwrap();
        let mut frame = [0.0; FRAME_SAMPLES];
        assert!(!old.pull_frame(&mut frame));
        for _ in 0..FRAME_SAMPLES {
            path.pcm.push(0.75).unwrap();
        }
        let mut new = path.replace_pcm_receiver();
        assert_eq!(new.underruns(), 1);
        assert_eq!(path.pcm.slots(), 4 * FRAME_SAMPLES);
        for _ in 0..FRAME_SAMPLES {
            path.pcm.push(0.25).unwrap();
        }
        assert!(new.pull_frame(&mut frame));
        assert_eq!(frame, [0.25; FRAME_SAMPLES]);
        assert!(old.pull_frame(&mut frame));
        assert_eq!(frame, [0.75; FRAME_SAMPLES]);
        assert!(!old.pull_frame(&mut frame));
    }

    #[test]
    fn underrun_yields_silence() {
        let (_tx, _path, mut out) = ReceivePath::new(SENDER, 16, 4).expect("构造接收路径");
        let mut frame: Frame = [1.0; FRAME_SAMPLES];
        assert!(!out.pull_frame(&mut frame), "没有数据时不该报告成功");
        assert!(frame.iter().all(|x| *x == 0.0), "下溢必须填静音");
        assert_eq!(out.underruns(), 1);
    }

    #[test]
    fn packets_flow_through_the_jitter_buffer() {
        // 网络侧塞 10 帧 → tick 足够多次 → 音频侧必须取到有声的帧。
        let (mut tx, mut path, mut out) = ReceivePath::new(SENDER, 32, 8).expect("构造接收路径");
        let mut codec = OpusCodec::with_defaults().expect("构造编码器");
        for index in 0..10_u32 {
            let payload = encode(&mut codec, index as usize);
            let packet = IncomingPacket::new(SENDER, index as u16, index * 480, &payload);
            assert!(tx.send(packet), "入队失败");
        }

        let mut frames: Vec<Frame> = Vec::new();
        for _ in 0..20 {
            path.tick();
            let mut frame: Frame = [0.0; FRAME_SAMPLES];
            if out.pull_frame(&mut frame) {
                frames.push(frame);
            }
        }
        assert!(!frames.is_empty(), "一帧都没取到");
        assert!(
            frames.iter().any(|f| f.iter().any(|s| s.abs() > 0.05)),
            "取到的全是静音——解码没生效"
        );
        let stats = path.stats();
        assert_eq!(stats.packets_in, 10, "10 个包都该进抖动缓冲");
        assert_eq!(stats.packets_rejected, 0);
    }

    #[test]
    fn packets_from_other_senders_are_ignored() {
        let (mut tx, mut path, _out) = ReceivePath::new(SENDER, 16, 4).expect("构造接收路径");
        let mut codec = OpusCodec::with_defaults().expect("构造编码器");
        let payload = encode(&mut codec, 0);
        assert!(tx.send(IncomingPacket::new(SENDER + 1, 0, 0, &payload)));
        for _ in 0..3 {
            path.tick();
        }
        assert_eq!(path.stats().packets_in, 0, "别的发送方的包不该进本实例");
    }

    #[test]
    fn packet_ring_full_is_reported_not_panicked() {
        // 环容量 2：塞 3 个包，第三个必须返回 false 而不是阻塞或 panic。
        let (mut tx, _path, _out) = ReceivePath::new(SENDER, 2, 4).expect("构造接收路径");
        let packet = IncomingPacket::new(SENDER, 0, 0, &[1, 2, 3]);
        assert!(tx.send(packet));
        assert!(tx.send(packet));
        assert!(!tx.send(packet), "环满应当返回 false");
    }

    #[test]
    fn packet_ring_and_device_starvation_are_separate_from_network_loss() {
        let (mut tx, mut path, mut pcm) = ReceivePath::new(SENDER, 2, 1).unwrap();
        path.set_drift_config(DriftConfig {
            enabled: false,
            ..DriftConfig::default()
        });
        let mut frame = [0.0; FRAME_SAMPLES];
        assert!(!pcm.pull_frame(&mut frame));
        let mut codec = OpusCodec::with_defaults().unwrap();
        let payload = encode(&mut codec, 0);
        let packet = |seq| IncomingPacket::new(SENDER, seq, u32::from(seq) * 480, &payload);
        assert!(tx.send(packet(0)));
        assert!(tx.send(packet(1)));
        assert!(!tx.send(packet(2)));
        path.tick();
        assert!(tx.send(packet(3)));
        path.tick();

        let stats = path.stats();
        assert_eq!(stats.packets_received, 4);
        assert_eq!(stats.packets_in, 3);
        assert_eq!(stats.packets_dropped_full, 1);
        assert_eq!(stats.packets_lost, 0);
        assert_eq!(stats.samples_dropped_full, FRAME_SAMPLES as u64);
        assert_eq!(stats.pcm_underruns, 1);
    }

    #[test]
    fn independent_keepalives_leave_media_loss_and_reordering_intact() {
        let (mut tx, mut path, _pcm) = ReceivePath::new(SENDER, 8, 8).unwrap();
        let mut codec = OpusCodec::with_defaults().unwrap();
        let payload = encode(&mut codec, 0);
        let packet = |seq| IncomingPacket::new(SENDER, seq, 1 + u32::from(seq) * 480, &payload);

        assert!(tx.send_with_media_clock(packet(0), true));
        path.note_keepalive(200);
        assert!(tx.send_with_media_clock(packet(2), true));
        assert_eq!(path.stats().packets_lost, 1);
        assert!(tx.send_with_media_clock(packet(1), true));
        assert!(tx.send_with_media_clock(packet(3), true));
        path.tick();
        assert_eq!(path.stats().packets_lost, 0);
        assert_eq!(path.stats().packets_in, 4);
    }

    #[test]
    fn sequence_gap_is_counted_and_concealed() {
        // P4-3 的地基：丢掉中间一个包，接收侧必须（1）数出来、（2）让 NetEQ 走 PLC，
        // 而不是把后面的音频往前挪。旧实现自己递增序号，这两件事都不会发生。
        let (mut tx, mut path, mut out) = ReceivePath::new(SENDER, 32, 8).expect("构造接收路径");
        let mut codec = OpusCodec::with_defaults().expect("构造编码器");
        for index in 0..12_u32 {
            if index == 5 {
                continue; // 网络把它丢了
            }
            let payload = encode(&mut codec, index as usize);
            let packet = IncomingPacket::new(SENDER, index as u16, index * 480, &payload);
            assert!(tx.send(packet), "入队失败");
        }

        let mut samples: Vec<f32> = Vec::new();
        for _ in 0..30 {
            path.tick();
            let mut frame: Frame = [0.0; FRAME_SAMPLES];
            if out.pull_frame(&mut frame) {
                samples.extend_from_slice(&frame);
            }
        }

        let stats = path.stats();
        assert_eq!(stats.packets_lost, 1, "序列号空洞应当被数成 1 个丢包");
        assert_eq!(stats.packets_in, 11, "其余 11 个包都该进抖动缓冲");
        assert_eq!(stats.frames_missing, 0, "缓冲里有数据，不该报缺帧");
        assert!(
            samples.iter().any(|s| s.abs() > 0.05),
            "输出全静音——PLC 没跑起来"
        );
    }

    #[test]
    fn a_keepalive_bridges_the_gap_without_counting_loss() {
        // 语音激活：门关着的时候不发音频，只每 200 ms 发一个静音标记（它占一个序号）。
        // 接收端必须把这段空洞**推过去但不记账**——否则 5 秒静默会变成 500 个「丢包」，
        // 而丢包率是这个项目里最不该说谎的数字。
        let (mut tx, mut path, _out) = ReceivePath::new(SENDER, 32, 4).expect("构造接收路径");
        let mut codec = OpusCodec::with_defaults().expect("构造编码器");
        let payload = encode(&mut codec, 0);
        for seq in [0_u16, 1] {
            let packet = IncomingPacket::new(SENDER, seq, u32::from(seq) * 480, &payload);
            assert!(tx.send(packet), "入队失败");
        }
        path.tick();
        // 门关了 20 帧：第 21 个包是保活标记，序号直接跳到 21。
        path.note_keepalive(21);
        // 之后又开口了。
        for seq in [22_u16, 23] {
            let packet = IncomingPacket::new(SENDER, seq, u32::from(seq) * 480, &payload);
            assert!(tx.send(packet), "入队失败");
        }
        for _ in 0..4 {
            path.tick();
        }
        assert_eq!(path.stats().packets_lost, 0, "保活标记之后的空洞不是丢包");
    }

    #[test]
    fn sequence_wraparound_is_not_mistaken_for_loss() {
        // 16 位序号回绕是真实存在的（65535 -> 0）。当成丢包会虚报 65 536 个丢包。
        let (mut tx, mut path, _out) = ReceivePath::new(SENDER, 64, 4).expect("构造接收路径");
        let mut codec = OpusCodec::with_defaults().expect("构造编码器");
        let payload = encode(&mut codec, 0);
        // 注意时间戳**不能**跟着序号一起回绕：真实 RTP 里时间戳按样本计数，48 kHz 下要 24.8 小时
        // 才回绕一次，而序号 11 分钟就回绕一次。让两者同步回绕等于伪造一个 11 分钟的时间倒流。
        for (seq, timestamp) in [
            (65_534_u16, 100_000_u32),
            (65_535, 100_480),
            (0, 100_960),
            (1, 101_440),
        ] {
            let packet = IncomingPacket::new(SENDER, seq, timestamp, &payload);
            assert!(tx.send(packet), "入队失败");
        }
        for _ in 0..4 {
            path.tick();
        }
        assert_eq!(path.stats().packets_lost, 0, "回绕不是丢包");
    }

    #[test]
    fn late_and_duplicate_packets_do_not_count_as_loss() {
        // 乱序后到的包（序号往回走）不该被记成丢包，否则弱网统计会双重计数。
        let (mut tx, mut path, _out) = ReceivePath::new(SENDER, 64, 4).expect("构造接收路径");
        let mut codec = OpusCodec::with_defaults().expect("构造编码器");
        let payload = encode(&mut codec, 0);
        for seq in [0_u16, 1, 2, 1, 3] {
            let packet = IncomingPacket::new(SENDER, seq, u32::from(seq) * 480, &payload);
            assert!(tx.send(packet), "入队失败");
        }
        for _ in 0..5 {
            path.tick();
        }
        assert_eq!(path.stats().packets_lost, 0, "重排/重复不是丢包");
    }
}

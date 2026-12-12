//! 会话上行门控、编码和发送。

use audio_core::AudioCodec;
use client_core::Client;
use tokio::net::UdpSocket;

use super::{
    App, Capture, DTX_QUIET_FRAMES, FRAME_MS, Host, KEEPALIVE_FRAMES, MAX_FRAMES_PER_TICK, OUT_BUF,
    SILENCE_PEAK, now_us,
};

/// 上行音源：真麦克风，或合成正弦音。
///
/// 两种音源各带一个编码器，但同一时刻只存在一个（枚举只能选一个变体），
/// 所以「每帧新建 Opus 编码器」这种事故不会发生。
pub(super) enum Source {
    Capture(Box<Capture>),
    Tone {
        tone: Box<crate::audio::Tone>,
        codec: Box<audio_core::OpusCodec>,
    },
}

impl Source {
    /// 取一帧，附带 VAD 概率和电平。PTT 关闭时不给 DSP 输入麦克风内容。
    fn pull(
        &mut self,
        allow_input: bool,
        echo: Option<&mut crate::echo::EchoPath>,
    ) -> Option<(audio_core::Frame, f32, f32)> {
        match self {
            Self::Capture(capture) => capture.pull_with_input(allow_input, echo),
            Self::Tone { tone, .. } => {
                let frame = tone.pull();
                let peak = frame.iter().fold(0.0_f32, |acc, s| acc.max(s.abs()));
                Some((frame, 1.0, peak))
            }
        }
    }

    fn encode(&mut self, frame: &audio_core::Frame, out: &mut [u8]) -> usize {
        match self {
            Self::Capture(capture) => capture.encode(frame, out),
            Self::Tone { codec, .. } => codec.encode(frame, out),
        }
    }
}

/// 上行发送的记账本与缓冲。
///
/// 编码器缓冲、包缓冲、七个计数器放在一起，是为了让 [`App::send_voice`] 能**只借
/// 几个字段**：上行路径里 `source` 已经被借走了，再借整个 `self` 编译器不让。
pub(super) struct TxPath {
    opus: [u8; audio_core::MAX_PACKET_BYTES],
    packet: [u8; OUT_BUF],
    /// 发出的语音包数。
    pub(super) frames_out: u64,
    /// 发出的字节数。
    pub(super) bytes_out: u64,
    /// 发送失败次数。
    pub(super) send_errors: u64,
    /// 这一段里真的发出去过。
    pub(super) since_emit: bool,
    /// 被门控拦下（没发）的帧数。
    pub(super) gated: u64,
    /// 补发预缓冲的次数。
    pub(super) preroll_flushes: u64,
    /// 门关着时发出去的保活标记数。
    pub(super) keepalives: u64,
}

impl Default for TxPath {
    fn default() -> Self {
        Self {
            opus: [0; audio_core::MAX_PACKET_BYTES],
            packet: [0; OUT_BUF],
            frames_out: 0,
            bytes_out: 0,
            send_errors: 0,
            since_emit: false,
            gated: 0,
            preroll_flushes: 0,
            keepalives: 0,
        }
    }
}

impl TxPath {
    /// 编码 + 加密 + 发一个语音包。
    fn voice(
        &mut self,
        client: &mut Client,
        source: &mut Source,
        frame: &audio_core::Frame,
        udp: &UdpSocket,
    ) {
        let len = source.encode(frame, &mut self.opus);
        if len == 0 {
            return;
        }
        match client.encode_voice(&self.opus[..len], &mut self.packet) {
            Ok(n) => {
                let sent = self.frames_out;
                transmit(
                    udp,
                    &self.packet[..n],
                    &mut self.frames_out,
                    &mut self.bytes_out,
                    &mut self.send_errors,
                );
                // 只有真的发出去了才算「上行在发」；发失败要能从界面上看出来。
                if self.frames_out > sent {
                    self.since_emit = true;
                }
            }
            Err(e) => {
                self.send_errors += 1;
                eprintln!("加密语音失败：{e}");
            }
        }
    }

    /// 发一个静音标记，维持 NAT 映射并通知接收端发送已暂停。
    /// 该包占用加密序号，媒体时钟保持原位。
    fn silence(&mut self, client: &mut Client, udp: &UdpSocket) {
        if let Ok(n) = client.encode_silence(&mut self.packet) {
            transmit(
                udp,
                &self.packet[..n],
                &mut self.frames_out,
                &mut self.bytes_out,
                &mut self.send_errors,
            );
        }
    }
}

impl App<'_> {
    pub(super) fn sample_ptt(&mut self) {
        let state = self.host.and_then(Host::ptt_state).unwrap_or(self.ptt);
        if state == self.applied_ptt {
            return;
        }
        self.applied_ptt = state;
        let held = state.held && self.gate.config().mode == audio_core::VoiceMode::Ptt;
        self.gate.set_ptt(held);
        if held {
            if let Some(Source::Capture(source)) = self.source.as_mut() {
                source.discard_queued();
                // 按照处理链报告的延迟，等新一轮输入到达输出端。
                self.ptt_warmup = (self.chain_ms / FRAME_MS as f32).ceil() as u32;
            }
        } else {
            self.ptt_warmup = 0;
        }
    }

    /// 上行：取至多两帧 → 门控 → 处理链（已在 `pull` 里跑过）→ Opus → 语音面。
    ///
    /// 门控在这里，是因为只有这里同时知道三件事：这一帧的电平、处理链给的 VAD 概率、
    /// 用户选的是哪种说话方式。往前一步（`Capture`）不知道用户的设置，往后一步
    /// （编码）已经没有「发不发」这个选择了。
    pub(super) fn send_voice(&mut self, udp: &UdpSocket) {
        if self.client.roster().my_channel() == 0 {
            if let Some(Source::Capture(capture)) = self.source.as_mut() {
                capture.discard_queued();
            }
            self.preroll.clear();
            self.gate_quiet = 0;
            return;
        }
        // 分字段借：`source` 要可变借，其余字段各自借，这样不必复制一份计数器出来。
        let Self {
            source,
            playout,
            client,
            tx,
            gate,
            preroll,
            preroll_limit,
            gate_quiet,
            self_level,
            local,
            ptt_warmup,
            applied_ptt,
            host,
            cfg,
            dtx_quiet,
            dtx_silent,
            ..
        } = self;
        let Some(source) = source.as_mut() else {
            return;
        };
        let max_frames = match source {
            // 采集环里可能积了不止一帧（设备时钟比定时器快一点），允许一次取两帧追上。
            Source::Capture(_) => MAX_FRAMES_PER_TICK,
            // 合成音源由 tick 驱动：一个 tick 一帧，取多了就是凭空把包率翻倍。
            Source::Tone { .. } => 1,
        };
        let ptt = gate.config().mode == audio_core::VoiceMode::Ptt;
        for _ in 0..max_frames {
            let echo = playout
                .as_mut()
                .map(|p| &mut p.echo)
                .filter(|path| path.active());
            // 不让静音期间的近端语音滞留在 AEC 的分块缓冲里。
            let allow_input = if ptt {
                applied_ptt.held && !local.muted
            } else {
                !local.muted || echo.is_none()
            };
            let Some((frame, vad, peak)) = source.pull(allow_input, echo) else {
                break;
            };
            // 电平在**门控之前**取：界面上「麦克风有信号但没在发」正是门控该有的样子。
            *self_level = self_level.max(peak);
            if local.muted {
                // 静音时清空预缓冲：解静音之后不该听到静音之前的 30 ms。
                preroll.clear();
                *gate_quiet = 0;
                continue;
            }

            let warming = ptt && *ptt_warmup > 0;
            *ptt_warmup = ptt_warmup.saturating_sub(1);
            let step = gate.step(audio_core::gate::peak_to_db(peak), vad);
            if !step.send {
                tx.gated += 1;
                *gate_quiet += 1;
                // 门关着：把这一帧攒进预缓冲（开门时补发），并定期发一个保活标记。
                if !ptt && *preroll_limit > 0 {
                    if preroll.len() == *preroll_limit {
                        preroll.pop_front();
                    }
                    preroll.push_back(frame);
                }
                if *gate_quiet >= KEEPALIVE_FRAMES {
                    *gate_quiet = 0;
                    tx.silence(client, udp);
                    tx.keepalives += 1;
                }
                continue;
            }
            *gate_quiet = 0;
            if warming {
                continue;
            }
            if !ptt && step.opened && !preroll.is_empty() {
                // 补发：先发攒下的（它们比当前帧早），再发当前帧。顺序必须是这样，
                // 否则对方的抖动缓冲看到的是倒序的序号，会当成重放丢掉。
                tx.preroll_flushes += 1;
                while let Some(held) = preroll.pop_front() {
                    tx.voice(client, source, &held, udp);
                }
            }
            // 门开着的时候不攒（上面只在门关着时 push），所以这里不需要再清。

            // DTX：安静够久就停发，只在边界发一个静音标记。默认关闭 ——
            // 一直发也有好处（NAT 保活、抖动统计连续），要不要省流量由用户决定。
            // 语音激活模式下这段基本走不到（门早就关了），留着是为了 `--voice open --dtx`。
            if cfg.dtx {
                if peak < SILENCE_PEAK {
                    *dtx_quiet += 1;
                    if *dtx_quiet >= DTX_QUIET_FRAMES && !*dtx_silent {
                        *dtx_silent = true;
                        tx.silence(client, udp);
                    }
                    continue;
                }
                *dtx_quiet = 0;
                *dtx_silent = false;
            }

            if ptt
                && host
                    .and_then(Host::ptt_state)
                    .is_some_and(|latest| latest != *applied_ptt)
            {
                return;
            }
            // 合成音也走 Opus：否则测的就不是真实链路。
            tx.voice(client, source, &frame, udp);
        }
    }

    /// 打点：测的是**语音面**的往返，而不是控制面的。
    pub(super) fn send_probe(&mut self, udp: &UdpSocket) {
        match self.client.encode_probe(now_us(), &mut self.tx.packet) {
            Ok(n) => {
                // 打点包使用加密序号。媒体时钟由语音帧独立推进。
                self.probes_sent += 1;
                transmit(
                    udp,
                    &self.tx.packet[..n],
                    &mut self.tx.frames_out,
                    &mut self.tx.bytes_out,
                    &mut self.tx.send_errors,
                );
            }
            Err(e) => {
                self.tx.send_errors += 1;
                eprintln!("加密打点包失败：{e}");
            }
        }
    }
}

/// 发一个语音面包，并记账。
///
/// 做成自由函数（而不是 `&mut self` 的方法）是为了让调用点能**分开借**：
/// 上行路径里 `self.capture` 已经被借走了，再借整个 `self` 编译器不让，
/// 但借几个互不相干的计数字段是可以的。
fn transmit(
    udp: &UdpSocket,
    bytes: &[u8],
    frames_out: &mut u64,
    bytes_out: &mut u64,
    send_errors: &mut u64,
) {
    match udp.try_send(bytes) {
        Ok(_) => {
            *frames_out += 1;
            *bytes_out += bytes.len() as u64;
        }
        Err(e) => {
            *send_errors += 1;
            if *send_errors <= 3 {
                eprintln!("发语音包失败：{e}");
            }
        }
    }
}

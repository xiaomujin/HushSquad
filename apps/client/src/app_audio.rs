//! 只替换失效方向的设备，不重连网络或重置成员、加密序列、媒体时钟。

use std::time::Instant;

use audio_core::MixControl;

use super::{App, Capture, FRAME_MS, Peer, Source, peer_track_settings};
use crate::audio::MeteredSource;
use crate::host::{AudioFaultView, LocalSettings};

impl App<'_> {
    /// 偏好跟着连接走，算法实例只在两路设备都可用时存在。
    pub(super) fn sync_echo(&mut self) {
        let mut active = false;
        let mut error = None;
        if let Some(playout) = &mut self.playout {
            playout.echo.set_enabled(
                self.cfg.echo_cancellation
                    && matches!(self.source, Some(Source::Capture(_)))
                    && self.client.roster().my_channel() != 0,
            );
            active = playout.echo.active();
            error = playout.echo.failure;
        }
        if active == self.audio.echo_cancellation && error == self.audio.echo_error.as_deref() {
            return;
        }
        self.audio.echo_cancellation = active;
        self.audio.echo_error = error.map(str::to_owned);
        self.preroll.clear();
        if let Some(Source::Capture(capture)) = &self.source {
            self.chain_ms = capture.chain_latency_ms();
            if active {
                self.chain_ms += audio_core::samples_to_ms(audio_core::echo::Echo::LATENCY_SAMPLES);
                if self.applied_ptt.held && self.gate.config().mode == audio_core::VoiceMode::Ptt {
                    self.ptt_warmup = self
                        .ptt_warmup
                        .max((self.chain_ms / FRAME_MS as f32).ceil() as u32);
                }
            }
        }
        self.dirty = true;
    }

    pub(super) fn select_device(&mut self, input: bool, selector: Option<String>) {
        if input {
            if self.cfg.no_mic || self.cfg.tone.is_some() || self.cfg.mic == selector {
                return;
            }
            self.cfg.mic = selector;
            self.restart_input(None);
        } else if !self.cfg.no_speaker && self.cfg.speaker != selector {
            self.cfg.speaker = selector;
            self.restart_output(None);
        }
    }

    fn restart_input(&mut self, cause: Option<AudioFaultView>) {
        let old = match self.source.take() {
            Some(Source::Capture(capture)) => Some(capture.device),
            None => None,
            Some(tone) => {
                self.source = Some(tone);
                return;
            }
        };
        self.audio.input_fault = Some(self.input.restart(old, cause));
        self.audio.input = None;
        self.chain_ms = 0.0;
        self.preroll.clear();
        self.gate.reset();
        self.gate_quiet = 0;
        self.dtx_quiet = 0;
        self.dtx_silent = false;
        self.ptt_warmup = 0;
        self.self_level = 0.0;
        self.tx.since_emit = false;
        self.dirty = true;
    }

    fn restart_output(&mut self, cause: Option<AudioFaultView>) {
        if let Some(old) = &self.playout {
            old.mix().set_deafened(true);
            for peer in self.peers.values_mut() {
                peer.detach_output();
            }
        }
        self.pending_track_removals.fill(false);
        self.audio.output_fault = Some(self.output.restart(self.playout.take(), cause));
        self.audio.output = None;
        self.dirty = true;
    }

    pub(super) fn on_stream_events(&mut self, now: Instant) {
        if let Some(error) = self.input.fault() {
            self.restart_input(Some(error));
        }
        if let Some(error) = self.output.fault() {
            self.restart_output(Some(error));
        }
        if let Some(result) = self.input.poll(now, self.cfg.mic.as_deref()) {
            let result = result.and_then(|device| {
                Capture::from_device(device, &self.cfg.chain)
                    .map_err(|message| self.input.retry(now, message))
            });
            match result {
                Ok(mut capture) => {
                    // 打开期间可能经历静音、PTT 或换房，禁止回放首帧之前采集的内容。
                    capture.discard_queued();
                    self.chain_ms = capture.chain_latency_ms();
                    if self.applied_ptt.held
                        && self.gate.config().mode == audio_core::VoiceMode::Ptt
                    {
                        self.ptt_warmup = (self.chain_ms / FRAME_MS as f32).ceil() as u32;
                    }
                    self.audio.input = Some(capture.stream_view());
                    self.audio.chain = Some(capture.chain_spec().to_owned());
                    self.audio.input_fault = None;
                    self.source = Some(Source::Capture(Box::new(capture)));
                }
                Err(fault) => self.audio.input_fault = Some(fault),
            }
            self.dirty = true;
        }
        if let Some(result) = self.output.poll(now, self.cfg.speaker.as_deref()) {
            match result {
                Ok(playout) => {
                    let mix = playout.mix();
                    mix.set_deafened(true);
                    let roster = self.client.roster();
                    for (&id, peer) in &mut self.peers {
                        if let Err(error) = peer.attach_output(mix, roster, &self.local, id) {
                            for peer in self.peers.values_mut() {
                                peer.detach_output();
                            }
                            tokio::task::spawn_blocking(move || drop(playout));
                            self.audio.output_fault =
                                Some(self.output.retry(now, error.to_string()));
                            self.dirty = true;
                            return;
                        }
                    }
                    mix.set_deafened(self.local.deafened);
                    self.audio.output = Some(playout.stream_view());
                    self.audio.output_fault = None;
                    self.playout = Some(playout);
                }
                Err(fault) => self.audio.output_fault = Some(fault),
            }
            self.dirty = true;
        }
    }
}

impl Peer {
    pub(super) fn detach_output(&mut self) {
        // 无扬声器期间继续解码，由会话抽干新环，防止积压旧语音。
        self.drain = Some(self.rx.path.replace_pcm_receiver());
        self.meter = None;
        self.track = None;
    }

    pub(super) fn attach_output(
        &mut self,
        mix: &MixControl,
        roster: &client_core::Roster,
        local: &LocalSettings,
        sender: u32,
    ) -> Result<(), audio_core::mix::MixError> {
        let pcm = self.drain.take().expect("切换期间每路 PCM 都由会话持有");
        let (source, meter) = MeteredSource::new(pcm);
        self.track = Some(mix.add_track_with_settings(
            usize::from(self.slot),
            Box::new(source),
            peer_track_settings(roster, local, sender),
        )?);
        self.meter = Some(meter);
        Ok(())
    }
}

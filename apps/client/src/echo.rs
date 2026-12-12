//! 播放线程只投递混音副本。Sonora 的两个方向都由会话线程按设备节奏驱动。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use audio_core::{FRAME_MS, Frame, SAMPLE_RATE, echo::Echo};

const FRAME_NS: u64 = FRAME_MS as u64 * 1_000_000;
const MAX_BACKLOG: usize = 8;

pub(crate) fn sample_ns(samples: usize) -> u64 {
    samples as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE)
}

struct Reference {
    epoch: u64,
    playback_ns: u64,
    frame: Frame,
}

pub(crate) struct RenderTap {
    generation: Arc<AtomicU64>,
    tx: rtrb::Producer<Reference>,
    next_ns: u64,
}

impl RenderTap {
    pub(crate) fn begin_buffer(&mut self, playback_ns: u64, remaining: usize) {
        // 回调可从上一混音帧的中间开始，也可能一次消耗多个 10 ms 帧。
        self.next_ns = playback_ns + sample_ns(remaining);
    }

    pub(crate) fn submit(&mut self, frame: &Frame) {
        let epoch = self.generation.load(Ordering::Acquire);
        if epoch & 1 != 0 {
            // 队列满时绝不等会话线程。消费侧检测积压并跳过过期参考。
            let _ = self.tx.push(Reference {
                epoch,
                playback_ns: self.next_ns,
                frame: *frame,
            });
        }
        self.next_ns += FRAME_NS;
    }
}

/// 随扬声器创建的有界参考环；麦克风切换或开关切换也必须隔离旧回调。
pub(crate) struct EchoPath {
    generation: Arc<AtomicU64>,
    rx: rtrb::Consumer<Reference>,
    processor: Option<Box<Echo>>,
    playback_ns: Option<u64>,
    pub(crate) failure: Option<&'static str>,
}

impl EchoPath {
    pub(crate) fn pair() -> (RenderTap, Self) {
        let generation = Arc::new(AtomicU64::new(0));
        let (tx, rx) = rtrb::RingBuffer::new(MAX_BACKLOG);
        (
            RenderTap {
                generation: Arc::clone(&generation),
                tx,
                next_ns: 0,
            },
            Self {
                generation,
                rx,
                processor: None,
                playback_ns: None,
                failure: None,
            },
        )
    }

    pub(crate) fn active(&self) -> bool {
        self.processor.is_some()
    }

    #[cfg(test)]
    pub(crate) fn take_reference(&mut self) -> Option<Frame> {
        self.rx.pop().ok().map(|reference| reference.frame)
    }

    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        if !enabled {
            self.failure = None;
        }
        if enabled == self.active() || self.failure.is_some() {
            return;
        }
        self.playback_ns = None;
        if enabled {
            self.processor = Some(Box::default());
            while self.rx.pop().is_ok() {}
        } else {
            self.processor = None;
        }
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn process(&mut self, mic: &mut Frame, capture_ns: u64) {
        if let Err(message) = self.try_process(mic, capture_ns) {
            self.set_enabled(false);
            self.failure = Some(message);
        }
    }

    fn try_process(&mut self, mic: &mut Frame, capture_ns: u64) -> Result<(), &'static str> {
        let Some(processor) = self.processor.as_mut() else {
            return Ok(());
        };
        let epoch = self.generation.load(Ordering::Relaxed);
        // 不强行一收一放：两块声卡有各自的晶振，允许某次采集前收到零帧或多帧。
        // 每帧最多处理一个有界队列快照；积压一整环时旧数据不再可靠。
        let count = self.rx.slots();
        if count == MAX_BACKLOG {
            self.playback_ns = None;
        }
        for _ in 0..count {
            let Ok(reference) = self.rx.pop() else { break };
            if reference.epoch != epoch || count == MAX_BACKLOG {
                continue;
            }
            processor.render(&reference.frame)?;
            self.playback_ns = Some(reference.playback_ns);
        }
        // 分析与处理在同一线程相邻执行，设备总延迟近似为 t_playback - t_capture。
        let delay = self
            .playback_ns
            .unwrap_or(capture_ns)
            .saturating_sub(capture_ns);
        processor.capture(mic, (delay.min(500_000_000) / 1_000_000) as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_core::FRAME_SAMPLES;

    #[test]
    fn disabled_is_bit_exact_and_reopening_rejects_old_frames() {
        let (mut tap, mut path) = EchoPath::pair();
        let mut samples = [0.125; FRAME_SAMPLES];
        tap.submit(&samples);
        assert!(path.take_reference().is_none());
        path.set_enabled(true);
        tap.submit(&samples);
        path.set_enabled(false);
        path.process(&mut samples, 0);
        assert_eq!(samples, [0.125; FRAME_SAMPLES]);
        path.set_enabled(true);
        assert!(path.take_reference().is_none());
        // 模拟关闭前已开始、重新启用后才提交的旧回调。
        tap.tx
            .push(Reference {
                epoch: 1,
                playback_ns: 0,
                frame: [f32::NAN; FRAME_SAMPLES],
            })
            .unwrap();
        tap.begin_buffer(10_000_000, 240);
        tap.submit(&samples);
        tap.submit(&samples);
        path.process(&mut samples, 0);
        assert!(path.active());
        assert_eq!(path.playback_ns, Some(25_000_000));
        assert_eq!(path.rx.slots(), 0);
    }

    #[test]
    fn backlog_is_bounded_and_bad_render_falls_back_until_reenabled() {
        let (mut tap, mut path) = EchoPath::pair();
        let mut mic = [0.125; FRAME_SAMPLES];
        path.set_enabled(true);
        for _ in 0..MAX_BACKLOG + 3 {
            tap.submit(&mic);
        }
        assert_eq!(path.rx.slots(), MAX_BACKLOG);
        path.process(&mut mic, 0);
        assert!(path.playback_ns.is_none());
        assert_eq!(path.rx.slots(), 0);
        tap.submit(&[f32::NAN; FRAME_SAMPLES]);
        let original = mic;
        path.process(&mut mic, 0);
        assert_eq!(mic, original);
        assert!(path.failure.is_some());
        path.set_enabled(true);
        assert!(!path.active());
        path.set_enabled(false);
        path.set_enabled(true);
        assert!(path.active() && path.failure.is_none());
    }
}

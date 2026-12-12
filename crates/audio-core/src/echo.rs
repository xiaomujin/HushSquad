//! AEC3 的双向接缝。渲染与采集都使用归一化的 48 kHz 单声道 10 ms 帧。
//! 只在会话线程调用；播放线程只递交混音副本，不等待分析结果。

use sonora::config::{EchoCanceller, MaxProcessingRate, Pipeline};
use sonora::{AudioProcessing, Config, StreamConfig};

use crate::{FRAME_SAMPLES, Frame, SAMPLE_RATE};

/// 独立于降噪档。一个实例只对应一对设备，换任一路时重新收敛。
pub struct Echo {
    apm: AudioProcessing,
    scratch: Frame,
}

impl Default for Echo {
    fn default() -> Self {
        let stream = StreamConfig::new(SAMPLE_RATE, 1);
        let apm = AudioProcessing::builder()
            .config(Config {
                pipeline: Pipeline {
                    maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz,
                    ..Default::default()
                },
                echo_canceller: Some(EchoCanceller {
                    // 高通由现有处理档决定，直通档也不额外加入。
                    enforce_high_pass_filtering: false,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .capture_config(stream)
            .render_config(stream)
            .build();
        Self {
            apm,
            scratch: [0.0; FRAME_SAMPLES],
        }
    }
}

impl Echo {
    /// 48 kHz 下 AEC3 的分块、抑制和分频合频延迟，脉冲测试锁定。
    pub const LATENCY_SAMPLES: usize = 430;

    /// 按实际播放节奏递交，包含静音帧。不把分析后的结果写回扬声器。
    pub fn render(&mut self, mixed: &Frame) -> Result<(), &'static str> {
        if !mixed.iter().all(|s| s.is_finite()) {
            return Err("播放参考信号异常");
        }
        self.apm
            .process_render_f32(&[mixed], &mut [&mut self.scratch])
            .map_err(|_| "播放参考分析失败")
    }

    /// delay_ms 为输入与输出的设备缓冲延迟之和。算法出错时保留原始上行。
    pub fn capture(&mut self, mic: &mut Frame, delay_ms: u32) -> Result<(), &'static str> {
        self.apm
            .set_stream_delay_ms(delay_ms.min(500) as i32)
            .map_err(|_| "音频延迟设置失败")?;
        self.apm
            .process_capture_f32(&[mic], &mut [&mut self.scratch])
            .map_err(|_| "麦克风回声消除失败")?;
        if !self.scratch.iter().all(|sample| sample.is_finite()) {
            return Err("回声消除输出异常");
        }
        *mic = self.scratch;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn impulse_latency() {
        let mut echo = Echo::default();
        assert_eq!(echo.apm.proc_sample_rate_hz(), 48_000);
        let silent = [0.0; FRAME_SAMPLES];
        let mut mic = silent;
        mic[0] = 0.75;
        echo.render(&silent).unwrap();
        echo.capture(&mut mic, 10).unwrap();
        let peak = mic
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
            .unwrap();
        assert_eq!(peak.0, Echo::LATENCY_SAMPLES);
        assert!(peak.1.abs() > 0.2);
    }

    #[test]
    fn suppresses_delayed_echo_without_muting_double_talk() {
        // 4 帧延迟 + 衰减的反射，最后一秒加入与远端不相关的近端信号。
        let mut echo = Echo::default();
        let mut history = [[0.0; FRAME_SAMPLES]; 6];
        let mut seed = 345_u32;
        let mut filtered = 0.0_f32;
        let mut before = 0.0;
        let mut after = 0.0;
        let mut local_energy = 0.0;
        let mut durations = Vec::new();
        for tick in 0..600 {
            let mut mic = [0.0; FRAME_SAMPLES];
            let mut render = [0.0; FRAME_SAMPLES];
            for (i, sample) in mic.iter_mut().enumerate() {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                filtered = 0.86 * filtered + 0.09 * (seed as i32 as f32 / i32::MAX as f32);
                render[i] = filtered;
                *sample = history[(tick + 2) % 6][i] * 0.55 + history[(tick + 1) % 6][i] * 0.15;
                if tick >= 500 {
                    *sample += 0.25
                        * (std::f32::consts::TAU * 330.0 * (tick * FRAME_SAMPLES + i) as f32
                            / 48000.0)
                            .sin();
                }
            }
            history[tick % 6] = render;
            let energy = |f: &Frame| f.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>();
            let power = energy(&mic);
            let start = std::time::Instant::now();
            echo.render(&render).unwrap();
            echo.capture(&mut mic, 40).unwrap();
            durations.push(start.elapsed());
            if (350..500).contains(&tick) {
                before += power;
                after += energy(&mic);
            } else if tick >= 520 {
                local_energy += energy(&mic);
            }
        }
        durations.sort_unstable();
        let reduction = 10.0 * (before / after.max(1e-20)).log10();
        let rms = (local_energy / (80 * FRAME_SAMPLES) as f64).sqrt();
        eprintln!(
            "AEC: ERLE={reduction:.1} dB, double-talk RMS={rms:.3}, p95={:?}",
            durations[569]
        );
        assert!(reduction >= 20.0, "回声衰减不足：{reduction} dB");
        assert!(rms > 0.08, "双讲时近端音量过低：{rms}");
    }
}

//! 一路设备一个恢复状态机。设备枚举、开流和停流可能等待驱动，不能占用 10 ms 收发循环。

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use audio_io::StreamEvent;
use tokio::sync::oneshot;

use crate::audio::{CaptureDevice, Playout};
use crate::host::AudioFaultView;

const FIRST_RETRY: Duration = Duration::from_millis(250);
const MAX_RETRY: Duration = Duration::from_secs(4);

pub(crate) trait Device: Send + Sized + 'static {
    const LABEL: &'static str;
    fn open(selector: Option<&str>, events: Sender<StreamEvent>) -> Result<Self, String>;
    fn ready(&self) -> bool;
}

impl Device for CaptureDevice {
    const LABEL: &'static str = "麦克风";

    fn open(selector: Option<&str>, events: Sender<StreamEvent>) -> Result<Self, String> {
        Self::open(selector, events)
    }

    fn ready(&self) -> bool {
        self.ready()
    }
}

impl Device for Playout {
    const LABEL: &'static str = "扬声器";

    fn open(selector: Option<&str>, events: Sender<StreamEvent>) -> Result<Self, String> {
        Self::start(selector, events)
    }

    fn ready(&self) -> bool {
        self.counters().frames.load(Ordering::Relaxed) != 0
    }
}

type Opened<T> = Result<(T, Receiver<StreamEvent>), String>;

enum State<T> {
    Live(Receiver<StreamEvent>),
    Waiting(Instant),
    Opening {
        result: oneshot::Receiver<Opened<T>>,
        obsolete: bool,
    },
}

pub(crate) struct Recovery<T> {
    state: State<T>,
    delay: Duration,
}

impl<T: Device> Recovery<T> {
    pub(crate) fn new(events: Receiver<StreamEvent>) -> Self {
        Self {
            state: State::Live(events),
            delay: FIRST_RETRY,
        }
    }

    pub(crate) fn fault(&self) -> Option<AudioFaultView> {
        let State::Live(events) = &self.state else {
            return None;
        };
        events.try_iter().find_map(|event| match &event {
            StreamEvent::Warning { kind, message } => {
                eprintln!("{}音频流警告（{kind}）：{message}", T::LABEL);
                None
            }
            StreamEvent::Fatal { .. } => AudioFaultView::from_event(&event),
        })
    }

    // 更换整个事件通道，避免旧流关停时的迟到错误击穿刚打开的新流。
    pub(crate) fn restart(
        &mut self,
        old: Option<T>,
        cause: Option<AudioFaultView>,
    ) -> AudioFaultView {
        if let Some(old) = old {
            tokio::task::spawn_blocking(move || drop(old));
        }
        if let Some(error) = cause {
            eprintln!("{}音频流失效：{}", T::LABEL, error.message);
        }
        self.delay = FIRST_RETRY;
        match &mut self.state {
            State::Opening { obsolete, .. } => *obsolete = true,
            _ => self.state = State::Waiting(Instant::now()),
        }
        AudioFaultView {
            kind: "recovering".into(),
            message: format!("正在重新打开{}", T::LABEL),
        }
    }

    pub(crate) fn retry(&mut self, now: Instant, message: String) -> AudioFaultView {
        self.state = State::Waiting(now + self.delay);
        self.delay = (self.delay * 2).min(MAX_RETRY);
        AudioFaultView {
            kind: "retrying".into(),
            message,
        }
    }

    /// 同一路最多一个后台任务。选择变更时丢弃在途结果，只按最后一次选择再开。
    pub(crate) fn poll(
        &mut self,
        now: Instant,
        selector: Option<&str>,
    ) -> Option<Result<T, AudioFaultView>> {
        match &mut self.state {
            State::Live(_) => None,
            State::Waiting(due) => {
                if *due <= now {
                    let selector = selector.map(str::to_owned);
                    let (tx, result) = oneshot::channel();
                    tokio::task::spawn_blocking(move || {
                        if !tx.is_closed() {
                            let _ = tx.send(open_ready::<T>(selector.as_deref()));
                        }
                    });
                    self.state = State::Opening {
                        result,
                        obsolete: false,
                    };
                }
                None
            }
            State::Opening { result, obsolete } => {
                let opened = match result.try_recv() {
                    Ok(value) => value,
                    Err(oneshot::error::TryRecvError::Empty) => return None,
                    Err(oneshot::error::TryRecvError::Closed) => {
                        Err("打开设备的任务意外结束".into())
                    }
                };
                if *obsolete {
                    tokio::task::spawn_blocking(move || drop(opened));
                    self.state = State::Waiting(now);
                    return None;
                }
                Some(match opened {
                    Ok((device, events)) => {
                        self.state = State::Live(events);
                        self.delay = FIRST_RETRY;
                        Ok(device)
                    }
                    Err(message) => Err(self.retry(now, message)),
                })
            }
        }
    }
}

/// WASAPI 接受 play 并不代表硬件已开始工作。看到首帧之前不清除告警。
fn open_ready<T: Device>(selector: Option<&str>) -> Opened<T> {
    let (tx, events) = mpsc::channel();
    let device = T::open(selector, tx)?;
    let deadline = Instant::now() + Duration::from_millis(audio_io::FIRST_CALLBACK_MS);
    loop {
        if device.ready() {
            return Ok((device, events));
        }
        if Instant::now() >= deadline {
            return Err(format!("{}未收到音频回调", T::LABEL));
        }
        match events.recv_timeout(Duration::from_millis(10)) {
            Ok(StreamEvent::Fatal { message, .. }) => return Err(message),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("设备流已关闭".into()),
            _ => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        target: Option<String>,
        events: Sender<StreamEvent>,
    }

    impl Device for Fake {
        const LABEL: &'static str = "测试";
        fn open(selector: Option<&str>, events: Sender<StreamEvent>) -> Result<Self, String> {
            if selector == Some("gone") {
                return Err("设备离线".into());
            }
            Ok(Self {
                target: selector.map(str::to_owned),
                events,
            })
        }
        fn ready(&self) -> bool {
            true
        }
    }

    fn invalidated() -> StreamEvent {
        StreamEvent::Fatal {
            kind: "StreamInvalidated".into(),
            message: "默认端点变更".into(),
        }
    }

    #[tokio::test]
    async fn default_switch_reopens_and_ignores_old_events() {
        let (old, rx) = mpsc::channel();
        let mut stream = Recovery::<Fake>::new(rx);
        old.send(StreamEvent::Warning {
            kind: "Xrun".into(),
            message: "抖动".into(),
        })
        .unwrap();
        assert!(stream.fault().is_none());
        old.send(invalidated()).unwrap();
        let error = stream.fault().unwrap();
        assert_eq!(stream.restart(None, Some(error)).kind, "recovering");
        assert!(old.send(invalidated()).is_err());
        let now = Instant::now();
        assert!(stream.poll(now, None).is_none());
        let device = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(ready) = stream.poll(now, None) {
                    break ready.unwrap();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(device.target, None);
        assert!(stream.fault().is_none());
        device.events.send(invalidated()).unwrap();
        assert!(stream.fault().is_some());
    }

    #[tokio::test]
    async fn rapid_selection_discards_an_already_opened_old_stream() {
        let (tx, result) = oneshot::channel();
        let mut stream = Recovery::<Fake> {
            state: State::Opening {
                result,
                obsolete: false,
            },
            delay: FIRST_RETRY,
        };
        assert!(tx.send(open_ready(Some("a"))).is_ok());
        stream.restart(None, None);
        stream.restart(None, None);
        let now = Instant::now();
        assert!(stream.poll(now, Some("b")).is_none());
        assert!(matches!(stream.state, State::Waiting(_)));
        let (explicit, _) = open_ready::<Fake>(Some("b")).unwrap();
        assert_eq!(explicit.target.as_deref(), Some("b"));
    }

    #[test]
    fn missing_selected_device_never_falls_back_and_backoff_is_bounded() {
        let mut stream = Recovery::<Fake>::new(mpsc::channel().1);
        let now = Instant::now();
        for ms in [250, 500, 1000, 2000, 4000, 4000] {
            let error = open_ready::<Fake>(Some("gone")).err().unwrap();
            assert_eq!(stream.retry(now, error).kind, "retrying");
            assert!(
                matches!(stream.state, State::Waiting(at) if at == now + Duration::from_millis(ms))
            );
        }
    }
}

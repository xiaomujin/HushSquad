use tokio::sync::watch;

/// 独立于普通指令队列的单次会话取消信号。每一次尝试都使用新的信号。
#[derive(Clone, Debug)]
pub struct Cancellation(watch::Sender<bool>);

impl Default for Cancellation {
    fn default() -> Self {
        Self(watch::channel(false).0)
    }
}

impl Cancellation {
    /// 唤醒等待中的会话，也取消尚未开始的会话。
    pub fn cancel(&self) {
        self.0.send_replace(true);
    }

    /// 用户是否已取消本次会话。
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    pub(crate) async fn cancelled(&self) {
        let mut receiver = self.0.subscribe();
        let _ = receiver.wait_for(|&cancelled| cancelled).await;
    }

    // 让取消与同步落盘具有明确的先后次序。网络和音频操作不得在这里执行。
    pub(crate) fn while_active<T>(
        &self,
        action: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let cancelled = self.0.borrow();
        if *cancelled {
            return Err("连接已取消".to_owned());
        }
        let outcome = action();
        drop(cancelled);
        outcome
    }
}

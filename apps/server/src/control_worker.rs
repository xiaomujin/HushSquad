//! 顺序执行控制请求，把同步认证与数据库调用交给阻塞执行器。

use std::sync::Arc;

use protocol::ControlMessage;
use server_core::{ControlJob, SessionId};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio::time::Instant;

use crate::{
    Shared,
    control::{AUTH_TIMEOUT_ERROR, enqueue_actions},
    now_ms,
};

/// 每个控制监听器按请求顺序应用控制变更，并限制为一个在途阻塞操作。
#[derive(Default)]
pub(crate) struct ControlDispatcher {
    ordered: Arc<Mutex<()>>,
}

impl ControlDispatcher {
    pub(crate) async fn dispatch(
        &self,
        shared: &Arc<Shared>,
        session_id: SessionId,
        frame: ControlMessage,
        auth_deadline: Option<Instant>,
    ) -> Result<(), String> {
        let ordered = Arc::clone(&self.ordered).lock_owned().await;
        let job = {
            let mut server = shared.server.lock().expect("锁没中毒");
            check_auth_deadline(auth_deadline)?;
            let step = server.prepare_control(session_id, frame, now_ms());
            enqueue_actions(shared, &mut server, step.actions);
            step.job
        };
        if let Some(job) = job {
            // 已开始的同步操作独立完成。认证结果在期限内才会应用到会话。
            tokio::spawn(Self::complete(
                Arc::clone(shared),
                ordered,
                job,
                auth_deadline,
            ))
            .await
            .map_err(|error| format!("控制请求处理失败：{error}"))??;
        }
        Ok(())
    }

    async fn complete(
        shared: Arc<Shared>,
        _ordered: OwnedMutexGuard<()>,
        mut job: ControlJob,
        auth_deadline: Option<Instant>,
    ) -> Result<(), String> {
        loop {
            let completion = tokio::task::spawn_blocking(move || job.run())
                .await
                .map_err(|error| format!("控制阻塞任务失败：{error}"))?;
            let next = {
                let mut server = shared.server.lock().expect("锁没中毒");
                check_auth_deadline(auth_deadline)?;
                let step = server.finish_control(completion);
                enqueue_actions(&shared, &mut server, step.actions);
                step.job
            };
            match next {
                Some(next) => job = next,
                None => return Ok(()),
            }
        }
    }
}

fn check_auth_deadline(deadline: Option<Instant>) -> Result<(), String> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(AUTH_TIMEOUT_ERROR.to_owned());
    }
    Ok(())
}

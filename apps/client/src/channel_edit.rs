//! 将频道编辑的 IPC 调用关联到同一条控制会话中的请求回执。

use std::collections::BTreeMap;

use client_core::{Client, ClientAction};
use tokio::sync::oneshot;

use crate::host::ChannelEdit;

/// 由会话持有。断开后销毁等待中的调用，避免重连沿用旧请求。
#[derive(Default)]
pub(crate) struct PendingChannelEdits(BTreeMap<u64, oneshot::Sender<Result<(), String>>>);

impl PendingChannelEdits {
    pub(crate) fn submit(
        &mut self,
        client: &mut Client,
        edit: ChannelEdit,
        reply: oneshot::Sender<Result<(), String>>,
    ) -> Option<ClientAction> {
        self.0.retain(|_, sender| !sender.is_closed());
        if reply.is_closed() {
            return None;
        }
        if !client.supports_channel_edit_results() {
            let _ = reply.send(Err("服务器需要升级后才能确认频道编辑结果".to_owned()));
            return None;
        }
        let action = match edit {
            ChannelEdit::Create {
                parent_id,
                name,
                flags,
                max_users,
            } => client.create_channel(parent_id, &name, flags, max_users),
            ChannelEdit::Update {
                channel_id,
                name,
                max_users,
                flags,
            } => client.update_channel(channel_id, name.as_deref(), max_users, flags),
            ChannelEdit::Move {
                channel_id,
                parent_id,
                position,
            } => client.move_channel(channel_id, parent_id, position),
            ChannelEdit::Delete { channel_id } => client.delete_channel(channel_id),
        };
        let ClientAction::Send(message) = &action else {
            unreachable!("频道编辑生成一条控制面请求");
        };
        self.0.insert(message.request_id, reply);
        Some(action)
    }

    /// 返回是否有 IPC 调用处理了这条结果。
    pub(crate) fn resolve(&mut self, action: &ClientAction) -> bool {
        let (request_id, result) = match action {
            ClientAction::ChannelEditConfirmed { request_id } => (*request_id, Ok(())),
            ClientAction::ServerError {
                request_id,
                message,
                fatal: false,
                ..
            } => (*request_id, Err(message.clone())),
            _ => return false,
        };
        self.0.remove(&request_id).is_some_and(|sender| {
            let _ = sender.send(result);
            true
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::control::proto::control_message::Kind;
    use protocol::control::proto::{ErrorCode, ServerHello};
    use protocol::{ControlMessage, caps};

    fn submit(
        edits: &mut PendingChannelEdits,
        client: &mut Client,
    ) -> (u64, oneshot::Receiver<Result<(), String>>) {
        let (sender, receiver) = oneshot::channel();
        let Some(ClientAction::Send(message)) =
            edits.submit(client, ChannelEdit::Delete { channel_id: 8 }, sender)
        else {
            panic!("期望频道编辑请求");
        };
        (message.request_id, receiver)
    }

    #[test]
    fn channel_edit_replies_follow_the_matching_request_across_retries() {
        let mut client = Client::new();
        client.on_message(ControlMessage {
            kind: Some(Kind::ServerHello(ServerHello {
                caps: caps::CHANNEL_EDIT_RESULTS,
                ..Default::default()
            })),
            ..Default::default()
        });
        let mut edits = PendingChannelEdits::default();
        let (old, wait_old) = submit(&mut edits, &mut client);
        drop(wait_old);
        let (current, mut wait_current) = submit(&mut edits, &mut client);
        assert!(!edits.resolve(&ClientAction::ChannelEditConfirmed { request_id: old }));
        assert!(!edits.resolve(&ClientAction::ServerError {
            request_id: 0,
            code: ErrorCode::PermissionDenied as u32,
            message: "另一个命令失败".to_owned(),
            fatal: false,
        }));
        assert!(matches!(
            wait_current.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(edits.resolve(&ClientAction::ChannelEditConfirmed {
            request_id: current
        }));
        assert_eq!(wait_current.try_recv().unwrap(), Ok(()));
    }
}

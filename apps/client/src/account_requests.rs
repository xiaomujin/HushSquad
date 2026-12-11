//! 会话内关联账号列表和权限修改的结果。会话结束即释放等待者。

use std::collections::BTreeMap;

use client_core::{Client, ClientAction};
use tokio::sync::oneshot;

use crate::host::{AccountView, Host};

type Reply = oneshot::Sender<Result<(), String>>;

#[derive(Default)]
pub(crate) struct AccountRequests {
    list: Option<List>,
    edits: BTreeMap<u64, (u32, Reply)>,
}

struct List {
    id: u64,
    replies: Vec<Reply>,
    permission_updates: BTreeMap<u32, u64>,
}

impl AccountRequests {
    pub(crate) fn list(&mut self, client: &mut Client, reply: Reply) -> Option<ClientAction> {
        if reply.is_closed() {
            return None;
        }
        if let Some(list) = &mut self.list {
            list.replies.retain(|reply| !reply.is_closed());
            if !list.replies.is_empty() {
                if list.replies.len() >= 32 {
                    let _ = reply.send(Err("账号列表已有太多请求在等待".to_owned()));
                } else {
                    list.replies.push(reply);
                }
                return None;
            }
        }
        let action = client.list_users();
        self.list = Some(List {
            id: request_id(&action),
            replies: vec![reply],
            permission_updates: BTreeMap::new(),
        });
        Some(action)
    }

    pub(crate) fn set_permissions(
        &mut self,
        client: &mut Client,
        user_id: u32,
        perms: u64,
        reply: Reply,
    ) -> Option<ClientAction> {
        if reply.is_closed() {
            return None;
        }
        if !client.supports_account_perm_results() {
            let _ = reply.send(Err("服务器需要升级后才能确认角色变更结果".to_owned()));
            return None;
        }
        self.edits.retain(|_, (_, reply)| !reply.is_closed());
        let action = client.set_user_perms(user_id, perms);
        self.edits.insert(request_id(&action), (user_id, reply));
        Some(action)
    }

    /// 将账号状态推给界面。返回是否有独立的调用消费了错误或回执。
    pub(crate) fn resolve(&mut self, action: &ClientAction, host: Option<&dyn Host>) -> bool {
        match action {
            ClientAction::UserList {
                request_id,
                entries,
            } => {
                if self.list.as_ref().is_none_or(|list| list.id != *request_id) {
                    return false;
                }
                let list = self.list.take().expect("已检查当前账号查询");
                if let Some(host) = host {
                    let views = entries
                        .iter()
                        .map(|entry| AccountView {
                            user_id: entry.user_id,
                            name: entry.username.clone(),
                            perms: list
                                .permission_updates
                                .get(&entry.user_id)
                                .copied()
                                .unwrap_or(entry.perms),
                            anonymous: entry.anonymous,
                            online: entry.online,
                        })
                        .collect::<Vec<_>>();
                    host.accounts(&views);
                }
                for reply in list.replies {
                    let _ = reply.send(Ok(()));
                }
                true
            }
            ClientAction::AccountPermsChanged {
                request_id,
                user_id,
                perms,
            } => {
                if let Some(list) = &mut self.list {
                    list.permission_updates.insert(*user_id, *perms);
                }
                if let Some(host) = host {
                    host.account_permissions(*user_id, *perms);
                }
                if self
                    .edits
                    .get(request_id)
                    .is_some_and(|(id, _)| id == user_id)
                    && let Some((_, reply)) = self.edits.remove(request_id)
                {
                    let _ = reply.send(Ok(()));
                    return true;
                }
                false
            }
            ClientAction::ServerError {
                request_id,
                message,
                fatal: false,
                ..
            } => {
                if self
                    .list
                    .as_ref()
                    .is_some_and(|list| list.id == *request_id)
                {
                    for reply in self.list.take().expect("已检查当前账号查询").replies {
                        let _ = reply.send(Err(message.clone()));
                    }
                    return true;
                }
                if let Some((_, reply)) = self.edits.remove(request_id) {
                    let _ = reply.send(Err(message.clone()));
                    return true;
                }
                false
            }
            _ => false,
        }
    }
}

fn request_id(action: &ClientAction) -> u64 {
    let ClientAction::Send(message) = action else {
        unreachable!("账号管理命令总会生成一条控制面请求");
    };
    message.request_id
}

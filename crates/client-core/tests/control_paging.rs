//! 控制面分块与分页在客户端侧的发布时机。

use client_core::{Client, ClientAction};
use protocol::control::proto as pb;
use protocol::control::proto::control_message::Kind;
use protocol::{ControlMessage, caps};

fn message(kind: Kind, request_id: u64) -> ControlMessage {
    ControlMessage {
        kind: Some(kind),
        request_id,
        ..Default::default()
    }
}

#[test]
fn only_the_completed_channel_snapshot_is_published() {
    let mut client = Client::new();
    let part = |index, channel_id, last| {
        message(
            Kind::ChannelSyncPart(pb::ChannelSyncPart {
                index,
                last,
                snapshot: Some(pb::ChannelSync {
                    channels: vec![pb::ChannelState {
                        channel_id,
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            }),
            0,
        )
    };
    client.on_message(message(
        Kind::ChannelSync(pb::ChannelSync {
            channels: vec![pb::ChannelState {
                channel_id: 10,
                ..Default::default()
            }],
            ..Default::default()
        }),
        0,
    ));
    assert!(client.on_message(part(0, 20, false)).is_empty());
    assert!(client.roster().channels().contains_key(&10));
    assert!(client.on_message(part(2, 30, true)).is_empty());
    assert_eq!(
        client
            .roster()
            .channels()
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        [10]
    );
    assert!(client.on_message(part(0, 20, false)).is_empty());
    let actions = client.on_message(part(1, 30, true));
    assert!(matches!(actions.as_slice(), [ClientAction::RosterChanged]));
    assert_eq!(
        client
            .roster()
            .channels()
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        [20, 30]
    );
}

#[test]
fn account_results_are_reassembled_only_for_the_active_request() {
    let mut client = Client::new();
    client.on_message(message(
        Kind::ServerHello(pb::ServerHello {
            caps: caps::CONTROL_PAGING,
            ..Default::default()
        }),
        0,
    ));
    let ClientAction::Send(old) = client.list_users() else {
        panic!("缺少首次分页请求")
    };
    let ClientAction::Send(first) = client.list_users() else {
        panic!("缺少重试分页请求")
    };
    let reply = |request, user_id, next_after_user_id| {
        message(
            Kind::UserListPage(pb::UserListPage {
                users: vec![pb::UserEntry {
                    user_id,
                    ..Default::default()
                }],
                next_after_user_id,
            }),
            request,
        )
    };
    assert!(client.on_message(reply(old.request_id, 1, 0)).is_empty());
    let actions = client.on_message(reply(first.request_id, 2, 2));
    let [ClientAction::Send(next)] = actions.as_slice() else {
        panic!("缺少下一页请求")
    };
    assert!(matches!(
        next.kind,
        Some(Kind::ListUsersPage(pb::ListUsersPage { after_user_id: 2 }))
    ));
    assert!(client.on_message(reply(first.request_id, 2, 2)).is_empty());
    let actions = client.on_message(reply(next.request_id, 4, 0));
    let [
        ClientAction::UserList {
            request_id,
            entries,
        },
    ] = actions.as_slice()
    else {
        panic!("缺少完整账号列表")
    };
    assert_eq!(*request_id, first.request_id);
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.user_id)
            .collect::<Vec<_>>(),
        [2, 4]
    );
}

#[test]
fn legacy_account_list_keeps_the_reply_id() {
    let mut client = Client::new();
    let ClientAction::Send(request) = client.list_users() else {
        panic!("缺少账号列表请求")
    };
    assert!(matches!(request.kind, Some(Kind::ListUsers(_))));
    let actions = client.on_message(message(
        Kind::UserList(pb::UserList::default()),
        request.request_id,
    ));
    assert!(matches!(
        actions.as_slice(),
        [ClientAction::UserList { request_id, entries }]
            if *request_id == request.request_id && entries.is_empty()
    ));
}

#[test]
fn later_page_failure_uses_the_initial_list_id() {
    let mut client = Client::new();
    client.on_message(message(
        Kind::ServerHello(pb::ServerHello {
            caps: caps::CONTROL_PAGING,
            ..Default::default()
        }),
        0,
    ));
    // 同一列表的协议校验错误和服务器错误都应结束同一个请求。
    for invalid_page in [false, true] {
        let ClientAction::Send(first) = client.list_users() else {
            panic!("缺少第一页请求")
        };
        let actions = client.on_message(message(
            Kind::UserListPage(pb::UserListPage {
                users: vec![pb::UserEntry {
                    user_id: 2,
                    ..Default::default()
                }],
                next_after_user_id: 2,
            }),
            first.request_id,
        ));
        let [ClientAction::Send(next)] = actions.as_slice() else {
            panic!("缺少第二页请求")
        };
        assert_ne!(first.request_id, next.request_id);
        let kind = if invalid_page {
            Kind::UserListPage(pb::UserListPage {
                users: vec![],
                next_after_user_id: 1,
            })
        } else {
            Kind::Error(pb::Error {
                code: pb::ErrorCode::PermissionDenied as u32,
                message: "无权继续读取账号列表".to_owned(),
                fatal: false,
            })
        };
        let actions = client.on_message(message(kind, next.request_id));
        assert!(matches!(
            actions.as_slice(),
            [ClientAction::ServerError { request_id, fatal: false, .. }]
                if *request_id == first.request_id
        ));
        assert!(
            client
                .on_message(message(
                    Kind::UserListPage(pb::UserListPage::default()),
                    next.request_id,
                ))
                .is_empty()
        );
    }
}

#[test]
fn permission_facts_expose_the_request_id_and_update_self_permissions() {
    let mut client = Client::new();
    assert!(!client.supports_account_perm_results());
    let ClientAction::Send(hello) = client.hello() else {
        panic!("缺少 ClientHello")
    };
    assert!(matches!(hello.kind, Some(Kind::ClientHello(hello))
        if hello.caps & caps::ACCOUNT_PERM_RESULTS != 0));
    client.on_message(message(
        Kind::ServerHello(pb::ServerHello {
            caps: caps::ACCOUNT_PERM_RESULTS,
            ..Default::default()
        }),
        0,
    ));
    assert!(client.supports_account_perm_results());
    client.on_message(message(
        Kind::AuthResult(pb::AuthResult {
            ok: true,
            user_id: 1,
            perms: 255,
            ..Default::default()
        }),
        0,
    ));
    let ClientAction::Send(request) = client.set_user_perms(2, 1) else {
        panic!("缺少权限修改请求")
    };
    let actions = client.on_message(message(
        Kind::PermsChanged(pb::PermsChanged {
            user_id: 2,
            perms: 1,
        }),
        request.request_id,
    ));
    assert!(matches!(
        actions.as_slice(),
        [ClientAction::AccountPermsChanged { request_id, user_id: 2, perms: 1 }]
            if *request_id == request.request_id
    ));
    assert_eq!(client.roster().self_perms(), 255);

    let actions = client.on_message(message(
        Kind::PermsChanged(pb::PermsChanged {
            user_id: 1,
            perms: 1,
        }),
        0,
    ));
    assert!(matches!(
        actions.as_slice(),
        [
            ClientAction::RosterChanged,
            ClientAction::AccountPermsChanged {
                request_id: 0,
                user_id: 1,
                perms: 1
            }
        ]
    ));
    assert_eq!(client.roster().self_perms(), 1);
}

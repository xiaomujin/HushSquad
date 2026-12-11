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
    let [ClientAction::UserList(entries)] = actions.as_slice() else {
        panic!("缺少完整账号列表")
    };
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.user_id)
            .collect::<Vec<_>>(),
        [2, 4]
    );
}

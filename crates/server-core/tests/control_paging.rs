//! 大控制面响应与旧客户端兼容性。

mod common;

use common::{MemAdmin, NOW, connect, roles, send_control, sent_messages, server};
use protocol::control::proto as pb;
use protocol::control::proto::control_message::Kind;
use protocol::{caps, encode_frame};

#[test]
fn an_oversize_roster_is_split_only_for_clients_that_support_it() {
    let mut server = server();
    let existing = connect(&mut server, "alice", "alice-pw", 1);
    for index in 0..160 {
        let id = server.add_channel(0, format!("房间 {index}"));
        server.channel_mut(id).unwrap().description = "a".repeat(500);
    }

    for (tag, capability) in [(2, 0), (3, caps::CONTROL_PAGING)] {
        let session = server.open_session("", [tag; 16], NOW).unwrap();
        send_control(
            &mut server,
            session,
            Kind::ClientHello(pb::ClientHello {
                caps: capability,
                ..Default::default()
            }),
            1,
        );
        let actions = send_control(
            &mut server,
            session,
            Kind::Auth(pb::Auth {
                method: Some(pb::auth::Method::Password(pb::PasswordAuth {
                    username: "alice".to_owned(),
                    password: "alice-pw".to_owned(),
                })),
                ..Default::default()
            }),
            2,
        );
        let messages: Vec<_> = sent_messages(&actions)
            .into_iter()
            .filter(|&(to, _)| to == session)
            .map(|(_, message)| message)
            .collect();
        let Some(Kind::AuthResult(result)) = &messages[0].kind else {
            panic!("期望先收到认证结果");
        };
        if capability == 0 {
            assert!(!result.ok);
            assert!(server.session(existing.id).unwrap().is_ready());
            continue;
        }
        assert!(result.ok);
        assert!(messages.len() > 2);
        let mut channels = 0;
        let mut users = 0;
        for (index, message) in messages[1..].iter().enumerate() {
            let Some(Kind::ChannelSyncPart(part)) = &message.kind else {
                panic!("期望收到频道分块");
            };
            encode_frame(message, &mut Vec::new()).unwrap();
            assert_eq!(part.index as usize, index);
            assert_eq!(part.last, index + 2 == messages.len());
            let snapshot = part.snapshot.as_ref().unwrap();
            channels += snapshot.channels.len();
            users += snapshot.users.len();
        }
        assert_eq!((channels, users), (160, 1));
    }
}

#[test]
fn an_admin_can_page_through_a_large_account_directory() {
    let (mut server, _) = roles();
    let admin = connect(&mut server, "alice", "alice-pw", 1);
    let member = connect(&mut server, "carol", "carol-pw", 3);
    let display_name = "a".repeat(700);
    let rows: Vec<_> = (1..=160)
        .rev()
        .map(|id| (id, display_name.as_str(), 1))
        .collect();
    server.set_user_admin(Box::new(MemAdmin::new(&rows)));

    let denied = send_control(
        &mut server,
        member.id,
        Kind::ListUsersPage(pb::ListUsersPage { after_user_id: 0 }),
        6,
    );
    assert!(matches!(
        &sent_messages(&denied)[0].1.kind,
        Some(Kind::Error(error)) if error.code == pb::ErrorCode::PermissionDenied as u32
    ));
    let legacy = send_control(&mut server, admin.id, Kind::ListUsers(pb::ListUsers {}), 7);
    assert!(matches!(
        &sent_messages(&legacy)[0].1.kind,
        Some(Kind::Error(_))
    ));

    let mut ids = Vec::new();
    let mut cursor = 0;
    for request_id in 8..12 {
        let actions = send_control(
            &mut server,
            admin.id,
            Kind::ListUsersPage(pb::ListUsersPage {
                after_user_id: cursor,
            }),
            request_id,
        );
        let (_, message) = sent_messages(&actions)[0];
        assert_eq!(message.request_id, request_id);
        encode_frame(message, &mut Vec::new()).unwrap();
        let Some(Kind::UserListPage(page)) = &message.kind else {
            panic!("期望收到账号列表的一页");
        };
        ids.extend(page.users.iter().map(|entry| entry.user_id));
        cursor = page.next_after_user_id;
        if cursor == 0 {
            break;
        }
        assert_eq!(Some(&cursor), ids.last());
    }
    assert_eq!(cursor, 0);
    assert_eq!(ids, (1..=160).collect::<Vec<_>>());
}

//! 启动会话的频道选择和加入确认。

use std::collections::BTreeSet;

use client_core::{ChannelInfo, Client, ClientAction, Roster};
use protocol::control::proto::ErrorCode;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

use crate::app::{report_terminal_error, write_actions};
use crate::host::Host;

// 与服务端和频道树的分组位一致。
const CONTAINER: u64 = 8;
// 房间状态在网络传输途中可能变化。限制自动重试次数，剩余的选择交给用户。
const MAX_JOIN_ATTEMPTS: usize = 3;

fn can_join(channel: &ChannelInfo) -> bool {
    channel.id != 0 && channel.flags & CONTAINER == 0
}

fn has_room(roster: &Roster, channel: &ChannelInfo, default_limit: u32) -> bool {
    let limit = if channel.max_users == 0 {
        default_limit
    } else {
        channel.max_users
    };
    roster.members_in(channel.id).count() < limit as usize
}

fn preferred_channel<'a>(roster: &'a Roster, wanted: &str) -> Option<&'a ChannelInfo> {
    if let Ok(id) = wanted.parse::<u32>() {
        roster.channels().get(&id)
    } else {
        roster
            .channels()
            .values()
            .find(|channel| channel.name == wanted && can_join(channel))
    }
}

fn choose_channel<'a>(
    roster: &'a Roster,
    preferred: Option<u32>,
    attempted: &BTreeSet<u32>,
    default_limit: u32,
) -> Option<&'a ChannelInfo> {
    let available = |channel: &&ChannelInfo| {
        can_join(channel)
            && !attempted.contains(&channel.id)
            && has_room(roster, channel, default_limit)
    };
    preferred
        .and_then(|id| roster.channels().get(&id))
        .filter(available)
        .or_else(|| roster.channels().values().find(available))
}

#[derive(Debug, PartialEq, Eq)]
enum JoinOutcome<'a> {
    Joined,
    Rejected { code: u32, message: &'a str },
}

fn join_outcome(actions: &[ClientAction], request: u64, target: u32) -> Option<JoinOutcome<'_>> {
    actions.iter().find_map(|action| match action {
        ClientAction::JoinConfirmed {
            request_id,
            channel_id,
        } if *request_id == request && *channel_id == target => Some(JoinOutcome::Joined),
        ClientAction::ServerError {
            request_id,
            code,
            message,
            fatal: false,
        } if *request_id == request => Some(JoinOutcome::Rejected {
            code: *code,
            message,
        }),
        _ => None,
    })
}

fn notice(host: Option<&dyn Host>, text: &str) {
    if let Some(host) = host {
        host.notice(text);
    } else {
        eprintln!("{text}");
    }
}

/// 自动加入首选或可用频道。若选择不可用，保留连接让用户从频道树中改选。
pub(super) async fn join_initial(
    control: &mut (impl AsyncRead + AsyncWrite + Unpin),
    client: &mut Client,
    buf: &mut [u8],
    wanted: &str,
    host: Option<&dyn Host>,
) -> Result<(), String> {
    let roster = client.roster();
    let default_limit = client.max_channel_users();
    let (preferred, mut fallback_reason) = if wanted.is_empty() {
        (None, None)
    } else {
        match preferred_channel(roster, wanted) {
            Some(channel) if !can_join(channel) => (
                None,
                Some(format!("频道「{}」是分组，不能加入", channel.name)),
            ),
            Some(channel) if !has_room(roster, channel, default_limit) => {
                (None, Some(format!("频道「{}」已满", channel.name)))
            }
            Some(channel) => (Some(channel.id), None),
            None => (None, Some(format!("原选频道「{wanted}」已不存在"))),
        }
    };
    let mut attempted = BTreeSet::new();
    for _ in 0..MAX_JOIN_ATTEMPTS {
        let Some(channel) = choose_channel(client.roster(), preferred, &attempted, default_limit)
        else {
            break;
        };
        let id = channel.id;
        let name = channel.name.clone();
        attempted.insert(id);
        let join = client.join_channel(id);
        let ClientAction::Send(message) = &join else {
            unreachable!("JoinChannel 总会生成一条控制面请求");
        };
        let request = message.request_id;
        write_actions(control, vec![join]).await?;
        loop {
            let n = control
                .read(buf)
                .await
                .map_err(|error| format!("读进房响应失败：{error}"))?;
            if n == 0 {
                return Err("等进房响应时服务器关闭了连接".to_owned());
            }
            let actions = client
                .on_bytes(&buf[..n])
                .map_err(|error| format!("控制面分帧失败：{error}"))?;
            let outcome = join_outcome(&actions, request, id);
            for action in &actions {
                report_terminal_error(host, action);
            }
            // 先处理本次读取里的致命状态，再根据请求 ID 使用非致命响应。
            match outcome {
                Some(JoinOutcome::Joined) => {
                    write_actions(control, actions).await?;
                    if let Some(reason) = fallback_reason {
                        let current = client.roster().my_channel();
                        if let Some(joined) = client.roster().channels().get(&current) {
                            notice(host, &format!("{reason}，已进入「{}」", joined.name));
                        } else {
                            notice(host, &format!("{reason}，目前未加入频道，请重新选择"));
                        }
                    }
                    return Ok(());
                }
                Some(JoinOutcome::Rejected { code, message }) => {
                    let reason = format!("无法加入「{name}」：{message}");
                    write_actions(control, actions).await?;
                    if [
                        ErrorCode::ChannelNotFound,
                        ErrorCode::ChannelFull,
                        ErrorCode::PermissionDenied,
                    ]
                    .into_iter()
                    .any(|known| known as u32 == code)
                    {
                        fallback_reason.get_or_insert(reason);
                        break;
                    }
                    notice(host, &format!("{reason}，连接已保留，请从频道列表选择"));
                    return Ok(());
                }
                None => write_actions(control, actions).await?,
            }
        }
    }
    let reason = fallback_reason
        .as_deref()
        .unwrap_or("当前没有可自动加入的频道");
    notice(host, &format!("{reason}，连接已保留，请从频道列表选择"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::ControlMessage;
    use protocol::control::proto::{ChannelState, ChannelSync, UserState, control_message::Kind};

    #[test]
    fn finds_first_joinable_room_after_group_and_full_room() {
        let mut client = Client::new();
        client.on_message(ControlMessage {
            protocol: protocol::PROTOCOL_VERSION,
            request_id: 0,
            kind: Some(Kind::ChannelSync(ChannelSync {
                channels: [(1, CONTAINER), (2, 0), (3, 0)]
                    .into_iter()
                    .map(|(channel_id, flags)| ChannelState {
                        channel_id,
                        flags,
                        ..Default::default()
                    })
                    .collect(),
                users: vec![UserState {
                    user_id: 11,
                    channel_id: 2,
                    ..Default::default()
                }],
                ..Default::default()
            })),
        });
        let roster = client.roster();
        assert_eq!(
            choose_channel(roster, None, &BTreeSet::new(), 1)
                .unwrap()
                .id,
            3
        );
        assert_eq!(
            choose_channel(roster, Some(2), &BTreeSet::new(), 2)
                .unwrap()
                .id,
            2
        );
        assert!(choose_channel(roster, Some(8), &BTreeSet::from([3]), 1).is_none());
    }

    #[tokio::test]
    async fn retries_when_the_preferred_room_fills_or_disappears_after_snapshot() {
        use protocol::control::proto::{AuthResult, Error, UserJoined};
        use tokio::io::{AsyncWriteExt, DuplexStream};

        async fn read_message(stream: &mut DuplexStream) -> ControlMessage {
            let mut frame = [0; 128];
            let mut framer = protocol::control::Framer::new();
            loop {
                let size = stream.read(&mut frame).await.unwrap();
                assert!(size > 0, "等待加入请求时连接关闭");
                if let Some(message) = framer.consume(&mut &frame[..size]).unwrap() {
                    return message;
                }
            }
        }

        for code in [ErrorCode::ChannelFull, ErrorCode::ChannelNotFound] {
            let message = |request_id, kind| ControlMessage {
                protocol: protocol::PROTOCOL_VERSION,
                request_id,
                kind: Some(kind),
            };
            let mut client = Client::new();
            client.on_message(message(
                1,
                Kind::AuthResult(AuthResult {
                    user_id: 42,
                    ok: true,
                    ..Default::default()
                }),
            ));
            client.on_message(message(
                0,
                Kind::ChannelSync(ChannelSync {
                    channels: [(1, CONTAINER), (2, 0), (3, 0)]
                        .into_iter()
                        .map(|(id, flags)| ChannelState {
                            channel_id: id,
                            name: id.to_string(),
                            flags,
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                }),
            ));
            let (mut client_stream, mut server_stream) = tokio::io::duplex(1024);
            let mut buf = [0; 128];
            let server = async {
                let first = read_message(&mut server_stream).await;
                assert!(
                    matches!(first.kind, Some(Kind::JoinChannel(join)) if join.channel_id == 2)
                );
                let rejection = Kind::Error(Error {
                    code: code as u32,
                    message: "频道不可用".to_owned(),
                    fatal: false,
                });
                // 前一房间、其他请求或广播发来的响应都不能代替当前请求的结果。
                let mut out = Vec::new();
                protocol::encode_frame(&message(0, rejection.clone()), &mut out).unwrap();
                protocol::encode_frame(&message(first.request_id, rejection), &mut out).unwrap();
                server_stream.write_all(&out).await.unwrap();

                let next = read_message(&mut server_stream).await;
                assert!(matches!(next.kind, Some(Kind::JoinChannel(join)) if join.channel_id == 3));
                assert_ne!(next.request_id, first.request_id);
                let mut out = Vec::new();
                protocol::encode_frame(
                    &message(
                        next.request_id,
                        Kind::UserJoined(UserJoined {
                            user: Some(UserState {
                                user_id: 42,
                                channel_id: 3,
                                ..Default::default()
                            }),
                        }),
                    ),
                    &mut out,
                )
                .unwrap();
                server_stream.write_all(&out).await.unwrap();
            };
            let (joined, ()) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                tokio::join!(
                    join_initial(&mut client_stream, &mut client, &mut buf, "2", None),
                    server
                )
            })
            .await
            .unwrap();
            joined.unwrap();
            assert_eq!(client.roster().my_channel(), 3);
        }
    }

    #[test]
    fn matches_only_the_issued_join_request_and_target() {
        let wrong = [
            ClientAction::RosterChanged,
            ClientAction::JoinConfirmed {
                request_id: 9,
                channel_id: 3,
            },
            ClientAction::JoinConfirmed {
                request_id: 8,
                channel_id: 2,
            },
        ];
        assert_eq!(join_outcome(&wrong, 8, 3), None);
        let right = [ClientAction::JoinConfirmed {
            request_id: 8,
            channel_id: 3,
        }];
        assert_eq!(join_outcome(&right, 8, 3), Some(JoinOutcome::Joined));
    }
}

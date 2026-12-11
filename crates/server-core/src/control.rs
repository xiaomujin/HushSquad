//! 控制面：ClientHello → Auth → ChannelSync → 频道结构 / 进频道 → UserJoined/Left → Ping/Pong。
//!
//! **先不做**：Whisper、多频道监听（这些消息在 proto 里有号，但这里只忽略并计数）。
//!
//! 这一层同样是 sans-io：吃一条 {@ControlMessage@}，吐一串 {@Action@}（发给谁、发什么、
//! 要不要关连接）。真正的 TCP + TLS 在传输层，测试里就是一个 `Vec`。

use protocol::control::proto as pb;
use protocol::control::proto::control_message::Kind;
use protocol::{ControlMessage, MAX_CHANNEL_USERS, PROTOCOL_VERSION, caps};

use crate::auth::{AuthError, AuthMethod, AuthOutcome, UserEntry};
use crate::channel::{Channel, ChannelId, FLAG_CONTAINER, UserId};
use crate::perms;
use crate::session::{SessionId, SessionState};
use crate::{Server, Session};

/// 控制面要执行的动作。
#[derive(Debug)]
pub enum Action {
    /// 给某个会话发一条消息。
    Send {
        /// 目标会话。
        to: SessionId,
        /// 消息。
        msg: ControlMessage,
    },
    /// 关闭某个会话（随后服务器会清理它）。
    Close {
        /// 目标会话。
        session: SessionId,
        /// 错误码（{@pb::ErrorCode@} 的数值；proto 里是 uint32）。
        code: u32,
        /// 人类可读的原因，只进日志。
        message: String,
    },
}

impl Action {
    fn send(to: SessionId, msg: ControlMessage) -> Self {
        Self::Send { to, msg }
    }
}

fn envelope(request_id: u64, kind: Kind) -> ControlMessage {
    ControlMessage {
        protocol: PROTOCOL_VERSION,
        request_id,
        kind: Some(kind),
    }
}

fn error_msg(code: pb::ErrorCode, message: &str, fatal: bool) -> ControlMessage {
    envelope(
        0,
        Kind::Error(pb::Error {
            code: code as u32,
            message: message.to_owned(),
            fatal,
        }),
    )
}

/// 带 `request_id` 的错误回复。
///
/// 管理类请求必须回带同一个 `request_id`：客户端靠它把「失败」对回到自己刚点的那个操作上，
/// 否则界面上只能显示一条不知道从哪来的错误。
fn error_reply(request_id: u64, code: pb::ErrorCode, message: &str) -> ControlMessage {
    envelope(
        request_id,
        Kind::Error(pb::Error {
            code: code as u32,
            message: message.to_owned(),
            fatal: false,
        }),
    )
}

/// 频道名最长多少个**字符**（不是字节：中文频道名 32 个字绰绰有余）。
const MAX_CHANNEL_NAME: usize = 32;
/// 频道树最大深度，根级算第 1 层。与 UI 的 `buildTree(maxDepth = 3)` 对齐。
const MAX_CHANNEL_DEPTH: u32 = 3;
/// 认得的 `flags` 位：1=临时 2=需要密码 4=只允许监听 8=分组。
///
/// 不认识的位**丢掉而不是报错**：将来加位时旧服务器会安静地忽略它，
/// 比让一次改名因为「多了个未知位」而失败要好。
const KNOWN_CHANNEL_FLAGS: u64 = 0b1111;

/// 校验并规范化频道名。
fn clean_channel_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("频道名不能为空".to_owned());
    }
    if name.chars().count() > MAX_CHANNEL_NAME {
        return Err(format!("频道名最长 {MAX_CHANNEL_NAME} 个字符"));
    }
    // `/` 会被客户端当成「频道路径」的暗示，而 v1 的频道没有路径这个概念。
    if name.contains('/') {
        return Err("频道名里不能有 /".to_owned());
    }
    if name.chars().any(char::is_control) {
        return Err("频道名里不能有控制字符".to_owned());
    }
    Ok(name.to_owned())
}

/// 一次控制处理的动作和可选的阻塞工作。调用方须按顺序完成该请求的全部步骤。
#[derive(Default)]
pub struct ControlStep {
    /// 现在就能发送的动作，须在释放状态锁前入队。
    pub actions: Vec<Action>,
    /// 可以在状态锁之外执行的工作。
    pub job: Option<ControlJob>,
}

impl From<Vec<Action>> for ControlStep {
    fn from(actions: Vec<Action>) -> Self {
        Self { actions, job: None }
    }
}

/// 一个独立的认证或存储操作。
pub struct ControlJob(Box<dyn FnOnce() -> CompletedWork + Send>);

impl ControlJob {
    fn new(work: impl FnOnce() -> CompletedWork + Send + 'static) -> Self {
        Self(Box::new(work))
    }

    /// 执行同步认证或存储。异步外壳应使用阻塞执行器。
    pub fn run(self) -> ControlCompletion {
        ControlCompletion((self.0)())
    }
}

/// 阻塞工作返回的数据，由 `Server::finish_control` 消费。
pub struct ControlCompletion(CompletedWork);

enum UserQuery {
    LegacyList,
    Page(UserId),
    Permissions(pb::SetUserPerms),
}

const ACCOUNT_PAGE_ROWS: usize = 64;

enum CompletedWork {
    Auth(SessionId, u64, Result<AuthOutcome, AuthError>),
    ListUsers(
        SessionId,
        u64,
        Option<UserId>,
        Result<Vec<UserEntry>, AuthError>,
    ),
    CheckPerms(
        SessionId,
        u64,
        pb::SetUserPerms,
        Result<Vec<UserEntry>, AuthError>,
    ),
    CommitPerms {
        session_id: SessionId,
        request_id: u64,
        target: UserId,
        changes: Vec<(UserId, u64)>,
        result: Result<(), AuthError>,
    },
    SaveChannels(SessionId, u64, Result<(), String>),
}

impl Server {
    /// 同步处理一条控制消息，用于独占核心的调用方。
    pub fn handle_control(
        &mut self,
        session_id: SessionId,
        msg: ControlMessage,
        now_ms: u64,
    ) -> Vec<Action> {
        let mut step = self.prepare_control(session_id, msg, now_ms);
        let mut actions = step.actions;
        while let Some(job) = step.job {
            step = self.finish_control(job.run());
            actions.extend(step.actions);
        }
        actions
    }

    /// 验证请求并执行不需要阻塞的步骤。
    pub fn prepare_control(
        &mut self,
        session_id: SessionId,
        msg: ControlMessage,
        now_ms: u64,
    ) -> ControlStep {
        self.metrics_mut().control_msgs += 1;

        let Some(session) = self.session(session_id) else {
            return ControlStep::default();
        };
        if session.state == SessionState::Closed {
            return ControlStep::default();
        }
        // 活着的证据：这条会话刚刚发了东西。回收靠它（`Server::sweep_idle`）。
        if let Some(session) = self.session_mut(session_id) {
            session.last_seen_ms = now_ms;
        }

        // 限速：超速只回一条 RATE_LIMITED，不断连接（断连接会让一次突发变成掉线）。
        let allowed = self
            .session_mut(session_id)
            .is_some_and(|s| s.control_rate.allow(now_ms));
        if !allowed {
            self.metrics_mut().control_rate_limited += 1;
            return vec![Action::send(
                session_id,
                error_reply(msg.request_id, pb::ErrorCode::RateLimited, "控制消息超速"),
            )]
            .into();
        }

        let request_id = msg.request_id;
        let mut job = None;
        let edits_channel = matches!(
            msg.kind,
            Some(
                Kind::CreateChannel(_)
                    | Kind::UpdateChannel(_)
                    | Kind::MoveChannel(_)
                    | Kind::DeleteChannel(_)
            )
        );
        let mut actions = match msg.kind {
            Some(Kind::ClientHello(hello)) => {
                self.on_client_hello(session_id, request_id, hello, now_ms)
            }
            Some(Kind::Auth(auth)) => return self.prepare_auth(session_id, request_id, auth),
            Some(Kind::JoinChannel(join)) => self.on_join_channel(session_id, request_id, join),
            Some(Kind::LeaveChannel(_)) => self.on_leave_channel(session_id),
            Some(Kind::SetSelfState(state)) => self.on_set_self_state(session_id, state),
            Some(Kind::MoveUser(req)) => self.on_move_user(session_id, request_id, req),
            Some(Kind::SetUserState(req)) => self.on_set_user_state(session_id, request_id, req),
            Some(Kind::KickUser(req)) => self.on_kick_user(session_id, request_id, req),
            Some(Kind::ListUsers(_)) => {
                return self.prepare_users(session_id, request_id, UserQuery::LegacyList);
            }
            Some(Kind::ListUsersPage(page)) => {
                return self.prepare_users(
                    session_id,
                    request_id,
                    UserQuery::Page(page.after_user_id),
                );
            }
            Some(Kind::SetUserPerms(req)) => {
                return self.prepare_users(session_id, request_id, UserQuery::Permissions(req));
            }
            Some(Kind::CreateChannel(req)) => {
                self.on_create_channel(session_id, request_id, req, &mut job)
            }
            Some(Kind::UpdateChannel(req)) => {
                self.on_update_channel(session_id, request_id, req, &mut job)
            }
            Some(Kind::MoveChannel(req)) => {
                self.on_move_channel(session_id, request_id, req, &mut job)
            }
            Some(Kind::DeleteChannel(req)) => {
                self.on_delete_channel(session_id, request_id, req, &mut job)
            }
            Some(Kind::Ping(ping)) => vec![Action::send(
                session_id,
                envelope(request_id, Kind::Pong(pb::Pong { ts_us: ping.ts_us })),
            )],
            Some(Kind::RekeyRequest(_)) => {
                // v1 不做在线换钥：把当前 epoch 回过去，客户端知道「还是这把钥匙」。
                // 真正的轮换走重连（协议草案 §10 第 6 条）。
                let epoch = u32::from(self.config().voice_key_epoch);
                vec![Action::send(
                    session_id,
                    envelope(
                        request_id,
                        Kind::RekeyResponse(pb::RekeyResponse { key_epoch: epoch }),
                    ),
                )]
            }
            _ => {
                // 未知 / 未实现的 oneof 分支：忽略并计数（协议草案 §9）。
                self.metrics_mut().control_ignored += 1;
                Vec::new()
            }
        };
        if edits_channel && job.is_none() && !actions.iter().any(|action| {
            matches!(action, Action::Send { msg, .. } if matches!(msg.kind, Some(Kind::Error(_))))
        }) {
            actions.extend(self.channel_edit_success(session_id, request_id));
        }
        ControlStep { actions, job }
    }

    /// 在服务器状态锁内接收结果。会话或权限失效时不应用迟到的查询和认证结果。
    pub fn finish_control(&mut self, completion: ControlCompletion) -> ControlStep {
        match completion.0 {
            CompletedWork::Auth(id, request, result) => {
                self.finish_auth(id, request, result).into()
            }
            CompletedWork::ListUsers(id, request, after, result) => {
                self.finish_list_users(id, request, after, result).into()
            }
            CompletedWork::CheckPerms(id, request, change, result) => {
                self.prepare_perms_commit(id, request, change, result)
            }
            CompletedWork::CommitPerms {
                session_id,
                request_id,
                target,
                changes,
                result,
            } => self
                .finish_perms_commit(session_id, request_id, target, changes, result)
                .into(),
            CompletedWork::SaveChannels(id, request, result) => {
                if !self.session(id).is_some_and(Session::is_ready) {
                    return ControlStep::default();
                }
                match result {
                    Ok(()) => self
                        .channel_edit_success(id, request)
                        .into_iter()
                        .collect::<Vec<_>>()
                        .into(),
                    Err(error) => vec![Action::send(
                        id,
                        error_reply(
                            request,
                            pb::ErrorCode::Internal,
                            &format!("频道改动已生效，但没能写进磁盘（重启会丢）：{error}"),
                        ),
                    )]
                    .into(),
                }
            }
        }
    }

    fn on_client_hello(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        hello: pb::ClientHello,
        now_ms: u64,
    ) -> Vec<Action> {
        let Some(session) = self.session(session_id) else {
            return Vec::new();
        };
        if session.state != SessionState::AwaitHello {
            self.metrics_mut().control_ignored += 1;
            return Vec::new();
        }
        let min = if hello.protocol_min == 0 {
            1
        } else {
            hello.protocol_min
        };
        let max = if hello.protocol_max == 0 {
            1
        } else {
            hello.protocol_max
        };
        if !(min..=max).contains(&PROTOCOL_VERSION) {
            return vec![
                Action::send(
                    session_id,
                    error_msg(pb::ErrorCode::UnsupportedVersion, "协议版本不兼容", true),
                ),
                Action::Close {
                    session: session_id,
                    code: pb::ErrorCode::UnsupportedVersion as u32,
                    message: format!("客户端支持 {min}..={max}，服务器只支持 {PROTOCOL_VERSION}"),
                },
            ];
        }

        // 能力位取交集：双方都置位才启用。
        let server_caps = caps::RED
            | caps::DTX
            | caps::STATS
            | caps::CONTROL_PAGING
            | caps::CHANNEL_EDIT_RESULTS
            | caps::ACCOUNT_PERM_RESULTS;
        let agreed = hello.caps & server_caps;

        let (session_id_u64, sender_id, voice_token, key_epoch, channel_epoch) = {
            let s = self.session(session_id).expect("上面查过");
            (
                s.id,
                s.sender_id,
                s.voice_token,
                u32::from(self.config().voice_key_epoch),
                s.channel
                    .and_then(|c| self.channel(c))
                    .map_or(0, |c| u32::from(c.epoch)),
            )
        };
        if let Some(s) = self.session_mut(session_id) {
            s.state = SessionState::AwaitAuth;
            s.caps = agreed;
        }
        let limits = self.config().limits;
        let hello_out = pb::ServerHello {
            protocol: PROTOCOL_VERSION,
            server_version: self.config().server_version.clone(),
            session_id: session_id_u64,
            sender_id,
            voice_host: self.config().voice_host.clone(),
            voice_port: u32::from(self.config().voice_port),
            voice_token: voice_token.to_vec(),
            key_epoch,
            channel_epoch,
            server_time_ms: now_ms,
            caps: agreed,
            limits: Some(limits),
        };
        vec![Action::send(
            session_id,
            envelope(request_id, Kind::ServerHello(hello_out)),
        )]
    }

    fn prepare_auth(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        auth: pb::Auth,
    ) -> ControlStep {
        if !self
            .session(session_id)
            .is_some_and(|s| s.state == SessionState::AwaitAuth)
        {
            self.metrics_mut().control_ignored += 1;
            return ControlStep::default();
        }

        let Some(method) = auth.method else {
            self.metrics_mut().auth_failures += 1;
            return vec![
                Action::send(
                    session_id,
                    envelope(
                        request_id,
                        Kind::AuthResult(pb::AuthResult {
                            ok: false,
                            error_code: pb::ErrorCode::AuthFailed as u32,
                            message: "缺少认证方式".to_owned(),
                            ..Default::default()
                        }),
                    ),
                ),
                Action::Close {
                    session: session_id,
                    code: pb::ErrorCode::AuthFailed as u32,
                    message: "缺少认证方式".to_owned(),
                },
            ]
            .into();
        };
        let authenticator = self.authenticator.clone();
        ControlStep {
            actions: Vec::new(),
            job: Some(ControlJob::new(move || {
                let method = match &method {
                    pb::auth::Method::Password(p) => AuthMethod::Password {
                        username: &p.username,
                        password: &p.password,
                    },
                    pb::auth::Method::DeviceToken(t) if t.username.is_empty() => {
                        AuthMethod::Anonymous {
                            token: &t.device_token,
                        }
                    }
                    pb::auth::Method::DeviceToken(t) => AuthMethod::DeviceToken {
                        username: &t.username,
                        token: &t.device_token,
                    },
                };
                CompletedWork::Auth(session_id, request_id, authenticator.authenticate(method))
            })),
        }
    }

    fn finish_auth(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        result: Result<AuthOutcome, AuthError>,
    ) -> Vec<Action> {
        if !self
            .session(session_id)
            .is_some_and(|s| s.state == SessionState::AwaitAuth)
        {
            return Vec::new();
        }
        match result {
            Ok(outcome) => {
                let Some(snapshot) = self.prepare_channel_sync(session_id, &outcome) else {
                    let message = "频道快照超过连接支持的大小，请升级客户端或联系管理员";
                    return vec![
                        Action::send(
                            session_id,
                            envelope(
                                request_id,
                                Kind::AuthResult(pb::AuthResult {
                                    ok: false,
                                    error_code: pb::ErrorCode::Internal as u32,
                                    message: message.to_owned(),
                                    ..Default::default()
                                }),
                            ),
                        ),
                        Action::Close {
                            session: session_id,
                            code: pb::ErrorCode::Internal as u32,
                            message: message.to_owned(),
                        },
                    ];
                };
                let mut actions = Vec::new();
                // 成员表按账号索引。新会话就绪前撤销旧会话，并先通知旧频道的成员。
                if let Some(previous) = self.session_of_user(outcome.user_id) {
                    actions.push(Action::send(
                        previous,
                        error_msg(pb::ErrorCode::Conflict, "同一账号已在另一条连接登录", true),
                    ));
                    actions.extend(self.close_session_actions(previous));
                }
                self.emit(crate::Event::AuthOk {
                    session: session_id,
                    user_id: outcome.user_id,
                });
                if let Some(s) = self.session_mut(session_id) {
                    s.state = SessionState::Ready;
                    // **身份来自用户表，不是连接顺序**。原来这里漏了 user_id，于是
                    // 每个会话拿的是 `open_session` 时的自增序号：先连上来的那个人
                    // 就变成 user 1，不管他是谁。表现是成员表里「名字与 id 对不上」，
                    // 客户端按 `AuthResult.user_id` 找自己时找错人（于是「我在频道 0」）。
                    s.user_id = outcome.user_id;
                    s.name = outcome.name;
                    s.perms = outcome.perms;
                }
                actions.push(Action::send(
                    session_id,
                    envelope(
                        request_id,
                        Kind::AuthResult(pb::AuthResult {
                            ok: true,
                            user_id: outcome.user_id,
                            perms: outcome.perms,
                            // 首次密码登录时下发，客户端存下来下次免密；
                            // 设备号登录时它本来就是客户端给的，不必再回。
                            device_token: outcome.device_token,
                            ..Default::default()
                        }),
                    ),
                ));
                actions.extend(
                    snapshot
                        .into_iter()
                        .map(|msg| Action::send(session_id, msg)),
                );
                actions
            }
            Err(err) => {
                self.metrics_mut().auth_failures += 1;
                // 只记原因短名：用户名与密码**永不**进日志。
                self.emit(crate::Event::AuthFailed {
                    session: session_id,
                    reason: match err {
                        AuthError::UnknownUser => "unknown_user",
                        AuthError::BadPassword => "bad_password",
                        AuthError::BadToken => "bad_token",
                        AuthError::Unsupported => "unsupported",
                        AuthError::Internal => "internal",
                        AuthError::AnonymousDisabled => "anonymous_disabled",
                        AuthError::TooManyAnonymous => "too_many_anonymous",
                        AuthError::Conflict => "conflict",
                    },
                });
                vec![
                    Action::send(
                        session_id,
                        envelope(
                            request_id,
                            Kind::AuthResult(pb::AuthResult {
                                ok: false,
                                error_code: pb::ErrorCode::AuthFailed as u32,
                                message: err.to_string(),
                                ..Default::default()
                            }),
                        ),
                    ),
                    Action::Close {
                        session: session_id,
                        code: pb::ErrorCode::AuthFailed as u32,
                        message: err.to_string(),
                    },
                ]
            }
        }
    }

    fn on_join_channel(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        join: pb::JoinChannel,
    ) -> Vec<Action> {
        if !self.session(session_id).is_some_and(Session::is_ready) {
            self.metrics_mut().control_ignored += 1;
            return Vec::new();
        }
        let channel_id = join.channel_id;
        if self.session(session_id).and_then(|s| s.channel) == Some(channel_id) {
            return vec![Action::send(
                session_id,
                envelope(
                    request_id,
                    Kind::UserJoined(pb::UserJoined {
                        user: self.user_state(session_id),
                    }),
                ),
            )];
        }
        if let Some(error) = self.channel_entry_error(channel_id, request_id) {
            return vec![Action::send(session_id, error)];
        }
        self.apply_channel_move(session_id, channel_id, request_id)
    }

    fn channel_entry_error(
        &self,
        channel_id: ChannelId,
        request_id: u64,
    ) -> Option<ControlMessage> {
        let Some(channel) = self.channel(channel_id) else {
            return Some(error_reply(
                request_id,
                pb::ErrorCode::ChannelNotFound,
                "频道不存在",
            ));
        };
        if channel.is_container() {
            return Some(error_reply(
                request_id,
                pb::ErrorCode::PermissionDenied,
                "这是分组，不能加入",
            ));
        }
        if !channel.has_room(self.config().max_channel_users) {
            return Some(error_reply(
                request_id,
                pb::ErrorCode::ChannelFull,
                "频道已满",
            ));
        }
        None
    }

    /// 自己加入和管理员移动共用同一条路径。客户端持有全服成员表，移动只改成员的频道。
    fn apply_channel_move(
        &mut self,
        session_id: SessionId,
        channel_id: ChannelId,
        join_request_id: u64,
    ) -> Vec<Action> {
        let old_channel = self.session(session_id).and_then(|s| s.channel);
        self.place_in_channel(session_id, channel_id);
        let Some(user) = self.user_state(session_id) else {
            return Vec::new();
        };
        let joined = Kind::UserJoined(pb::UserJoined { user: Some(user) });
        let mut actions: Vec<_> = self
            .sessions_ready()
            .map(|session| {
                let request_id = if session.id == session_id {
                    join_request_id
                } else {
                    0
                };
                Action::send(session.id, envelope(request_id, joined.clone()))
            })
            .collect();

        // 成员变了，两个受影响的频道都要更新语音 epoch。
        actions.extend(self.broadcast_channel_state(channel_id));
        if let Some(old) = old_channel {
            actions.extend(self.broadcast_channel_state(old));
        }
        actions
    }

    fn broadcast_membership(&self, kind: Kind) -> Vec<Action> {
        self.sessions_ready()
            .map(|session| Action::send(session.id, envelope(0, kind.clone())))
            .collect()
    }

    /// 连接结束后，移除成员，并更新原频道仍在线成员的语音 epoch。
    pub(crate) fn session_departure_actions(
        &self,
        user_id: UserId,
        channel: Option<ChannelId>,
    ) -> Vec<Action> {
        let mut actions = self.broadcast_membership(Kind::UserLeft(pb::UserLeft { user_id }));
        if let Some(channel) = channel {
            actions.extend(self.broadcast_channel_state(channel));
        }
        actions
    }

    /// 把一个频道的当前快照推给它的成员 + 自己。
    fn broadcast_channel_state(&self, channel_id: ChannelId) -> Vec<Action> {
        let Some(state) = self.channel_state(channel_id) else {
            return Vec::new();
        };
        self.channel_sessions(channel_id)
            .map(|session| {
                Action::send(
                    session.id,
                    envelope(
                        0,
                        Kind::ChannelUpdated(pb::ChannelUpdated {
                            channel: Some(state.clone()),
                        }),
                    ),
                )
            })
            .collect()
    }

    fn on_leave_channel(&mut self, session_id: SessionId) -> Vec<Action> {
        let Some(channel) = self.session(session_id).and_then(|s| s.channel) else {
            return Vec::new();
        };
        self.remove_from_channel(session_id);
        let mut actions = self.broadcast_membership(Kind::UserUpdated(pb::UserUpdated {
            user: self.user_state(session_id),
        }));
        actions.extend(self.broadcast_channel_state(channel));
        actions
    }

    fn on_set_self_state(&mut self, session_id: SessionId, state: pb::SetSelfState) -> Vec<Action> {
        if let Some(s) = self.session_mut(session_id) {
            s.self_mute = state.self_mute;
            s.self_deaf = state.self_deaf;
        }
        let Some(user_state) = self.user_state(session_id) else {
            return Vec::new();
        };
        let mut targets = self.channel_peers(session_id);
        targets.push(session_id);
        targets
            .into_iter()
            .filter(|to| self.session(*to).is_some_and(Session::is_ready))
            .map(|to| {
                Action::send(
                    to,
                    envelope(
                        0,
                        Kind::UserUpdated(pb::UserUpdated {
                            user: Some(user_state.clone()),
                        }),
                    ),
                )
            })
            .collect()
    }

    /// 一个频道的快照。
    fn channel_state(&self, id: ChannelId) -> Option<pb::ChannelState> {
        let c = self.channel(id)?;
        Some(pb::ChannelState {
            channel_id: c.id,
            parent_id: c.parent,
            name: c.name.clone(),
            position: c.position,
            max_users: c.advertised_max_users(),
            flags: c.flags,
            description: c.description.clone(),
            channel_epoch: u32::from(c.epoch),
        })
    }

    /// 先生成认证成功后的快照。尺寸不合适时仍保留已有会话。
    fn prepare_channel_sync(
        &self,
        session_id: SessionId,
        outcome: &AuthOutcome,
    ) -> Option<Vec<ControlMessage>> {
        let previous_channel = self
            .session_of_user(outcome.user_id)
            .and_then(|previous| self.session(previous))
            .and_then(|previous| previous.channel);
        let channels = self
            .channels()
            .keys()
            .filter_map(|&id| {
                let mut channel = self.channel_state(id)?;
                if previous_channel == Some(id) {
                    channel.channel_epoch = u32::from(self.next_epoch);
                }
                Some(channel)
            })
            .collect();
        let mut users: Vec<_> = self
            .sessions_ready()
            .filter(|session| session.user_id != outcome.user_id)
            .filter_map(|session| self.user_state(session.id))
            .collect();
        let mut joining = self.user_state(session_id)?;
        joining.user_id = outcome.user_id;
        joining.name.clone_from(&outcome.name);
        let self_channel_id = joining.channel_id;
        users.push(joining);
        let full = envelope(
            0,
            Kind::ChannelSync(pb::ChannelSync {
                channels,
                users,
                self_channel_id,
            }),
        );
        if full.fits_frame() {
            return Some(vec![full]);
        }
        if self.session(session_id)?.caps & caps::CONTROL_PAGING == 0 {
            return None;
        }
        let Some(Kind::ChannelSync(sync)) = full.kind else {
            return None;
        };
        let parts = protocol::control::split_channel_sync(sync)?;
        Some(
            parts
                .into_iter()
                .map(|part| envelope(0, Kind::ChannelSyncPart(part)))
                .collect(),
        )
    }

    fn user_state(&self, session_id: SessionId) -> Option<pb::UserState> {
        let s = self.session(session_id)?;
        Some(pb::UserState {
            user_id: s.user_id,
            sender_id: s.sender_id,
            name: s.name.clone(),
            channel_id: s.channel.unwrap_or(0),
            self_mute: s.self_mute,
            self_deaf: s.self_deaf,
            server_mute: s.server_mute,
            server_deaf: s.server_deaf,
            priority_speaker: 0,
            listening_channel_ids: Vec::new(),
        })
    }

    // ------------------------------------------------------------ 管理与权限（ADR-0016）

    /// 管理类请求的公共前置：会话就绪 + 有权限。
    ///
    /// 返回 `Some(actions)` 表示「到此为止」；`None` 表示可以继续。
    fn require(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        need: u64,
    ) -> Option<Vec<Action>> {
        let (ready, actor_perms) = match self.session(session_id) {
            Some(session) => (session.is_ready(), session.perms),
            None => return Some(Vec::new()),
        };
        if !ready {
            self.metrics_mut().control_ignored += 1;
            return Some(Vec::new());
        }
        if !perms::has(actor_perms, need) {
            self.metrics_mut().permission_denied += 1;
            return Some(vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::PermissionDenied,
                    "没有权限做这件事（需要管理员给你分配角色）",
                ),
            )]);
        }
        None
    }

    /// 某个账号当前在线的那条会话。
    fn session_of_user(&self, user_id: UserId) -> Option<SessionId> {
        self.sessions_ready()
            .find(|session| session.user_id == user_id)
            .map(|session| session.id)
    }

    /// 把一个 `UserState` 推给这些人（去重，且只推给就绪的会话）。
    fn push_user_state(&self, targets: &[SessionId], user_state: &pb::UserState) -> Vec<Action> {
        let mut targets: Vec<SessionId> = targets
            .iter()
            .copied()
            .filter(|to| self.session(*to).is_some_and(Session::is_ready))
            .collect();
        targets.sort_unstable();
        targets.dedup();
        targets
            .into_iter()
            .map(|to| {
                Action::send(
                    to,
                    envelope(
                        0,
                        Kind::UserUpdated(pb::UserUpdated {
                            user: Some(user_state.clone()),
                        }),
                    ),
                )
            })
            .collect()
    }

    /// 所有带 `ADMIN` 位的会话（管理面板要跟着变）。
    fn admin_sessions(&self) -> Vec<SessionId> {
        self.sessions_ready()
            .filter(|session| perms::has(session.perms, perms::ADMIN))
            .map(|session| session.id)
            .collect()
    }

    /// 把别人移到另一个频道。需要 `MOVE_ANYONE`。
    fn on_move_user(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        req: pb::MoveUser,
    ) -> Vec<Action> {
        if let Some(actions) = self.require(session_id, request_id, perms::MOVE_ANYONE) {
            return actions;
        }
        let Some(target) = self.session_of_user(req.user_id) else {
            return vec![Action::send(
                session_id,
                error_reply(request_id, pb::ErrorCode::InvalidArgument, "这个人不在线"),
            )];
        };
        let actor_perms = self.session(session_id).map_or(0, |s| s.perms);
        let target_perms = self.session(target).map_or(0, |s| s.perms);
        if !perms::can_act_on(actor_perms, target_perms) {
            self.metrics_mut().permission_denied += 1;
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::PermissionDenied,
                    "不能移动权限比你高的人",
                ),
            )];
        }
        if self.session(target).and_then(|s| s.channel) == Some(req.channel_id) {
            return Vec::new();
        }
        if let Some(error) = self.channel_entry_error(req.channel_id, request_id) {
            return vec![Action::send(session_id, error)];
        }
        self.apply_channel_move(target, req.channel_id, 0)
    }

    /// 改别人的服务器侧状态（被管理员静音 / 闭麦）。需要 `MUTE_OTHERS`。
    fn on_set_user_state(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        req: pb::SetUserState,
    ) -> Vec<Action> {
        if let Some(actions) = self.require(session_id, request_id, perms::MUTE_OTHERS) {
            return actions;
        }
        let Some(target) = self.session_of_user(req.user_id) else {
            return vec![Action::send(
                session_id,
                error_reply(request_id, pb::ErrorCode::InvalidArgument, "这个人不在线"),
            )];
        };
        let actor_perms = self.session(session_id).map_or(0, |s| s.perms);
        let target_perms = self.session(target).map_or(0, |s| s.perms);
        if !perms::can_act_on(actor_perms, target_perms) {
            self.metrics_mut().permission_denied += 1;
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::PermissionDenied,
                    "不能静音权限比你高的人",
                ),
            )];
        }
        if let Some(s) = self.session_mut(target) {
            if let Some(mute) = req.server_mute {
                s.server_mute = mute;
            }
            if let Some(deaf) = req.server_deaf {
                s.server_deaf = deaf;
            }
        }
        let Some(user_state) = self.user_state(target) else {
            return Vec::new();
        };
        // 推给：他所在频道的人 + 他自己 + 动手的管理员（他可能不在同一个频道）。
        let mut targets = self.channel_peers(target);
        targets.push(target);
        targets.push(session_id);
        self.push_user_state(&targets, &user_state)
    }

    /// 踢出服务器。需要 `KICK`。
    fn on_kick_user(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        req: pb::KickUser,
    ) -> Vec<Action> {
        if let Some(actions) = self.require(session_id, request_id, perms::KICK) {
            return actions;
        }
        let Some(target) = self.session_of_user(req.user_id) else {
            return vec![Action::send(
                session_id,
                error_reply(request_id, pb::ErrorCode::InvalidArgument, "这个人不在线"),
            )];
        };
        if target == session_id {
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::InvalidArgument,
                    "不能踢自己（想退出请断开连接）",
                ),
            )];
        }
        let actor_perms = self.session(session_id).map_or(0, |s| s.perms);
        let target_perms = self.session(target).map_or(0, |s| s.perms);
        if !perms::can_act_on(actor_perms, target_perms) {
            self.metrics_mut().permission_denied += 1;
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::PermissionDenied,
                    "不能踢权限比你高的人",
                ),
            )];
        }
        // 原因只在**给被踢的人看的那条消息**里，不进日志（日志只记事件与 id）。
        let reason = if req.reason.is_empty() {
            "被管理员移出了服务器".to_owned()
        } else {
            format!("被管理员移出了服务器：{}", req.reason)
        };
        self.emit(crate::Event::SessionKilled {
            session: target,
            reason: crate::KillReason::Kicked,
        });
        self.metrics_mut().kicks += 1;
        let mut actions = vec![Action::send(
            target,
            envelope(
                request_id,
                Kind::Error(pb::Error {
                    code: pb::ErrorCode::Kicked as u32,
                    message: reason,
                    fatal: true,
                }),
            ),
        )];
        let mut departure = self.close_session_actions(target);
        if let Some(Action::Close { code, .. }) = departure.last_mut() {
            *code = pb::ErrorCode::Kicked as u32;
        }
        actions.extend(departure);
        actions
    }

    fn prepare_users(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        query: UserQuery,
    ) -> ControlStep {
        if let Some(actions) = self.require(session_id, request_id, perms::ADMIN) {
            return actions.into();
        }
        let Some(admin) = self.user_admin.clone() else {
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::Internal,
                    "这个服务器没有接账号管理",
                ),
            )]
            .into();
        };
        ControlStep {
            actions: Vec::new(),
            job: Some(ControlJob::new(move || match query {
                UserQuery::Permissions(change) => {
                    CompletedWork::CheckPerms(session_id, request_id, change, admin.list_users())
                }
                UserQuery::LegacyList => {
                    CompletedWork::ListUsers(session_id, request_id, None, admin.list_users())
                }
                UserQuery::Page(after) => CompletedWork::ListUsers(
                    session_id,
                    request_id,
                    Some(after),
                    admin.list_users_after(after, ACCOUNT_PAGE_ROWS + 1),
                ),
            })),
        }
    }

    fn finish_list_users(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        after: Option<UserId>,
        result: Result<Vec<UserEntry>, AuthError>,
    ) -> Vec<Action> {
        if self.session(session_id).is_none() {
            return Vec::new();
        }
        if let Some(actions) = self.require(session_id, request_id, perms::ADMIN) {
            return actions;
        }
        let entries = match result {
            Ok(entries) => entries,
            Err(error) => {
                return vec![Action::send(
                    session_id,
                    error_reply(request_id, pb::ErrorCode::Internal, &error.to_string()),
                )];
            }
        };
        let online: Vec<UserId> = self.sessions_ready().map(|s| s.user_id).collect();
        let mut users: Vec<_> = entries
            .into_iter()
            .map(|entry| pb::UserEntry {
                user_id: entry.user_id,
                username: entry.username,
                perms: entry.perms,
                anonymous: entry.anonymous,
                online: online.contains(&entry.user_id),
            })
            .collect();
        let message = if after.is_some() {
            let mut more = users.len() > ACCOUNT_PAGE_ROWS;
            users.truncate(ACCOUNT_PAGE_ROWS);
            loop {
                let next_after_user_id = if more {
                    users.last().map_or(0, |entry| entry.user_id)
                } else {
                    0
                };
                let message = envelope(
                    request_id,
                    Kind::UserListPage(pb::UserListPage {
                        users: users.clone(),
                        next_after_user_id,
                    }),
                );
                if message.fits_frame() {
                    break message;
                }
                if users.len() <= 1 {
                    break error_reply(
                        request_id,
                        pb::ErrorCode::Internal,
                        "账号记录超过控制帧限制",
                    );
                }
                users.pop();
                more = true;
            }
        } else {
            let message = envelope(request_id, Kind::UserList(pb::UserList { users }));
            if message.fits_frame() {
                message
            } else {
                error_reply(
                    request_id,
                    pb::ErrorCode::Internal,
                    "账号列表过大，请升级客户端以分页读取",
                )
            }
        };
        vec![Action::send(session_id, message)]
    }

    fn prepare_perms_commit(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        req: pb::SetUserPerms,
        result: Result<Vec<UserEntry>, AuthError>,
    ) -> ControlStep {
        let Some(session) = self.session(session_id) else {
            return ControlStep::default();
        };
        let (actor_id, actor_perms) = (session.user_id, session.perms);
        if let Some(actions) = self.require(session_id, request_id, perms::ADMIN) {
            return actions.into();
        }
        let (Some(admin), Ok(users)) = (self.user_admin.clone(), result) else {
            return vec![Action::send(
                session_id,
                error_reply(request_id, pb::ErrorCode::Internal, "读账号库失败"),
            )]
            .into();
        };
        let current = users.iter().find(|entry| entry.user_id == actor_id);
        if !perms::can_grant(actor_perms, req.perms)
            || !current.is_some_and(|entry| entry.perms == actor_perms)
        {
            self.metrics_mut().permission_denied += 1;
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::PermissionDenied,
                    "不能授予自己没有的权限，或本会话的权限已失效",
                ),
            )]
            .into();
        }
        let Some(target) = users
            .iter()
            .find(|entry| entry.user_id == req.user_id)
            .cloned()
        else {
            return vec![Action::send(
                session_id,
                error_reply(request_id, pb::ErrorCode::InvalidArgument, "没有这个账号"),
            )]
            .into();
        };
        // 2. 不能改权限比自己高的人（降级同僚要走自己的权限范围）。
        if !perms::can_act_on(actor_perms, target.perms) {
            self.metrics_mut().permission_denied += 1;
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::PermissionDenied,
                    "不能改权限比你高的人",
                ),
            )]
            .into();
        }

        // 3. 服主位：要么原子转移，要么拒绝。
        let mut changes: Vec<(UserId, u64)> = Vec::new();
        let wants_owner = req.perms & perms::OWNER != 0;
        let is_owner = target.perms & perms::OWNER != 0;
        if wants_owner && !is_owner {
            // 转移：先把旧服主的位清掉。旧服主失去 OWNER 后仍是管理员。
            for entry in &users {
                if entry.user_id != req.user_id && entry.perms & perms::OWNER != 0 {
                    changes.push((entry.user_id, entry.perms & !perms::OWNER));
                }
            }
        } else if is_owner && !wants_owner {
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::Conflict,
                    "服务器必须有一个服主；要换人请把服主位直接给新的人",
                ),
            )]
            .into();
        }
        changes.push((req.user_id, req.perms));

        // 检查事务提交后仍存在管理员。
        let admin_left = users.iter().any(|entry| {
            let perms = changes
                .iter()
                .find(|(user, _)| *user == entry.user_id)
                .map_or(entry.perms, |(_, perms)| *perms);
            perms::has(perms, perms::ADMIN)
        });
        if !admin_left {
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::Conflict,
                    "不能把最后一个管理员降级（服务器会没人能管了）",
                ),
            )]
            .into();
        }
        let expected: Vec<_> = users
            .iter()
            .map(|entry| (entry.user_id, entry.perms))
            .collect();
        ControlStep {
            actions: Vec::new(),
            job: Some(ControlJob::new(move || {
                let result = admin.set_perms_batch(&expected, &changes);
                CompletedWork::CommitPerms {
                    session_id,
                    request_id,
                    target: req.user_id,
                    changes,
                    result,
                }
            })),
        }
    }

    fn finish_perms_commit(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        target: UserId,
        changes: Vec<(UserId, u64)>,
        result: Result<(), AuthError>,
    ) -> Vec<Action> {
        if let Err(error) = result {
            if self.session(session_id).is_none() {
                return Vec::new();
            }
            let code = if error == AuthError::Conflict {
                pb::ErrorCode::Conflict
            } else {
                pb::ErrorCode::Internal
            };
            return vec![Action::send(
                session_id,
                error_reply(request_id, code, &error.to_string()),
            )];
        }
        // 事务已经提交，即使请求者此时断线，也要把结果应用到仍在线的会话。
        for session in self.sessions.values_mut().filter(|s| s.is_ready()) {
            if let Some((_, perms)) = changes.iter().find(|(id, _)| *id == session.user_id) {
                session.perms = *perms;
            }
        }
        let requester_expects_receipt = self.session(session_id).is_some_and(|session| {
            session.is_ready() && session.caps & caps::ACCOUNT_PERM_RESULTS != 0
        });
        let admins = self.admin_sessions();
        let mut actions = Vec::new();
        for (user_id, new_perms) in changes {
            self.emit(crate::Event::PermsChanged { user_id });
            let mut recipients = admins.clone();
            recipients.extend(
                self.sessions_ready()
                    .filter(|s| s.user_id == user_id)
                    .map(|s| s.id),
            );
            // 请求者即使在提交后失去管理员权限，也要收到目标账号的回执。
            let confirm_target = requester_expects_receipt && user_id == target;
            if confirm_target {
                recipients.push(session_id);
            }
            recipients.sort_unstable();
            recipients.dedup();
            for to in recipients {
                let reply_id = if confirm_target && to == session_id {
                    request_id
                } else {
                    0
                };
                actions.push(Action::send(
                    to,
                    envelope(
                        reply_id,
                        Kind::PermsChanged(pb::PermsChanged {
                            user_id,
                            perms: new_perms,
                        }),
                    ),
                ));
            }
        }
        actions
    }

    // ------------------------------------------------------------ 频道结构（P7-2）

    fn channel_edit_success(&self, session_id: SessionId, request_id: u64) -> Option<Action> {
        self.session(session_id)
            .filter(|session| session.is_ready() && session.caps & caps::CHANNEL_EDIT_RESULTS != 0)
            .map(|_| {
                Action::send(
                    session_id,
                    envelope(
                        request_id,
                        Kind::ChannelEditResult(pb::ChannelEditResult {}),
                    ),
                )
            })
    }

    /// 把一条频道消息发给所有就绪会话。
    ///
    /// 频道树是**全局**的：任何结构变化都要让所有人看到，而不是只告诉「相关的人」。
    /// 一个只在 A 频道的人也必须知道 B 频道被改名了，否则他下次看到的树是旧的。
    fn broadcast_channel_msg(&self, kind: &Kind) -> Vec<Action> {
        self.sessions_ready()
            .map(|session| Action::send(session.id, envelope(0, kind.clone())))
            .collect()
    }

    fn note_channel_change(&mut self, channel: ChannelId, action: &'static str) {
        self.metrics_mut().channel_changes += 1;
        self.emit(crate::Event::ChannelChanged { channel, action });
    }

    fn commit_channel_change(
        &mut self,
        channel: ChannelId,
        action: &'static str,
        session_id: SessionId,
        request_id: u64,
    ) -> Option<ControlJob> {
        self.note_channel_change(channel, action);
        let store = self.channel_store.clone()?;
        let snapshot = self.channel_snapshot();
        Some(ControlJob::new(move || {
            CompletedWork::SaveChannels(session_id, request_id, store.save(&snapshot))
        }))
    }

    /// 创建、改名与移动共用同级重名判定。
    fn sibling_name_conflict(
        &self,
        parent: ChannelId,
        name: &str,
        ignore: Option<ChannelId>,
        request_id: u64,
    ) -> Option<ControlMessage> {
        let lowered = name.to_lowercase();
        self.channels()
            .values()
            .any(|channel| {
                channel.parent == parent
                    && Some(channel.id) != ignore
                    && channel.name.to_lowercase() == lowered
            })
            .then(|| {
                error_reply(
                    request_id,
                    pb::ErrorCode::Conflict,
                    &format!("同级已经有叫「{name}」的频道了"),
                )
            })
    }

    /// 按给定顺序把兄弟的 `position` 重排成 0..n-1（顺手把 `parent` 也写上）。
    fn renumber(&mut self, parent: ChannelId, order: &[ChannelId]) {
        for (index, id) in order.iter().enumerate() {
            if let Some(channel) = self.channels.get_mut(id) {
                channel.parent = parent;
                channel.position = index as u32;
            }
        }
    }

    /// 新建频道。需要 `CREATE_CHANNEL`。
    fn on_create_channel(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        req: pb::CreateChannel,
        job: &mut Option<ControlJob>,
    ) -> Vec<Action> {
        if let Some(actions) = self.require(session_id, request_id, perms::CREATE_CHANNEL) {
            return actions;
        }
        let name = match clean_channel_name(&req.name) {
            Ok(name) => name,
            Err(message) => {
                return vec![Action::send(
                    session_id,
                    error_reply(request_id, pb::ErrorCode::InvalidArgument, &message),
                )];
            }
        };
        if req.parent_id != 0 {
            if self.channel(req.parent_id).is_none() {
                return vec![Action::send(
                    session_id,
                    error_reply(request_id, pb::ErrorCode::ChannelNotFound, "父频道不存在"),
                )];
            }
            if self.depth_of(req.parent_id) >= MAX_CHANNEL_DEPTH {
                return vec![Action::send(
                    session_id,
                    error_reply(
                        request_id,
                        pb::ErrorCode::InvalidArgument,
                        &format!("频道树最多 {MAX_CHANNEL_DEPTH} 层，这个位置已经到底了"),
                    ),
                )];
            }
        }
        if let Some(error) = self.sibling_name_conflict(req.parent_id, &name, None, request_id) {
            return vec![Action::send(session_id, error)];
        }
        if req.max_users > MAX_CHANNEL_USERS {
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::InvalidArgument,
                    &format!("人数上限最多 {MAX_CHANNEL_USERS}"),
                ),
            )];
        }

        let mut channel = Channel::new(0, req.parent_id, name);
        channel.flags = req.flags & KNOWN_CHANNEL_FLAGS;
        channel.max_users = req.max_users;
        let Some(id) = self.insert_channel(channel) else {
            return vec![Action::send(
                session_id,
                error_reply(request_id, pb::ErrorCode::Internal, "频道 ID 已耗尽"),
            )];
        };
        *job = self.commit_channel_change(id, "create", session_id, request_id);

        let mut actions = Vec::new();
        if let Some(state) = self.channel_state(id) {
            actions.extend(
                self.broadcast_channel_msg(&Kind::ChannelAdded(pb::ChannelAdded {
                    channel: Some(state),
                })),
            );
        }
        actions
    }

    /// 改名 / 人数上限 / 标志位。需要 `MANAGE_CHANNEL`。
    fn on_update_channel(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        req: pb::UpdateChannel,
        job: &mut Option<ControlJob>,
    ) -> Vec<Action> {
        if let Some(actions) = self.require(session_id, request_id, perms::MANAGE_CHANNEL) {
            return actions;
        }
        let Some(existing) = self.channel(req.channel_id) else {
            return vec![Action::send(
                session_id,
                error_reply(request_id, pb::ErrorCode::ChannelNotFound, "频道不存在"),
            )];
        };
        let parent = existing.parent;
        let was_container = existing.is_container();
        let occupied = existing.members.len();

        let mut name = None;
        if let Some(raw) = &req.name {
            let cleaned = match clean_channel_name(raw) {
                Ok(cleaned) => cleaned,
                Err(message) => {
                    return vec![Action::send(
                        session_id,
                        error_reply(request_id, pb::ErrorCode::InvalidArgument, &message),
                    )];
                }
            };
            if let Some(error) =
                self.sibling_name_conflict(parent, &cleaned, Some(req.channel_id), request_id)
            {
                return vec![Action::send(session_id, error)];
            }
            name = Some(cleaned);
        }
        if let Some(max_users) = req.max_users
            && max_users > MAX_CHANNEL_USERS
        {
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::InvalidArgument,
                    &format!("人数上限最多 {MAX_CHANNEL_USERS}"),
                ),
            )];
        }
        // 设成分组之前必须没人：分组不可加入，里面挂着人就变成「幽灵成员」——
        // 他们既不在任何能进的频道里，也没人能看见他们。
        if let Some(flags) = req.flags {
            let becoming_container = flags & FLAG_CONTAINER != 0 && !was_container;
            if becoming_container && occupied > 0 {
                return vec![Action::send(
                    session_id,
                    error_reply(
                        request_id,
                        pb::ErrorCode::Conflict,
                        &format!("频道里还有 {occupied} 个人，先把人移到别的频道再设成分组"),
                    ),
                )];
            }
        }

        if let Some(channel) = self.channel_mut(req.channel_id) {
            if let Some(name) = name {
                channel.name = name;
            }
            if let Some(max_users) = req.max_users {
                channel.max_users = max_users;
            }
            if let Some(flags) = req.flags {
                channel.flags = flags & KNOWN_CHANNEL_FLAGS;
            }
        }
        *job = self.commit_channel_change(req.channel_id, "update", session_id, request_id);

        let mut actions = Vec::new();
        if let Some(state) = self.channel_state(req.channel_id) {
            actions.extend(
                self.broadcast_channel_msg(&Kind::ChannelUpdated(pb::ChannelUpdated {
                    channel: Some(state),
                })),
            );
        }
        actions
    }

    /// 移动 / 排序。需要 `MANAGE_CHANNEL`。
    ///
    /// 「插在第几位」由前端算好（拖拽落点判定在 UI 里做），服务器只负责：
    /// 防成环、深度不超、`position` 夹到合法范围、两个父级的顺序在**一次落盘**里重排。
    fn on_move_channel(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        req: pb::MoveChannel,
        job: &mut Option<ControlJob>,
    ) -> Vec<Action> {
        if let Some(actions) = self.require(session_id, request_id, perms::MANAGE_CHANNEL) {
            return actions;
        }
        let Some(existing) = self.channel(req.channel_id) else {
            return vec![Action::send(
                session_id,
                error_reply(request_id, pb::ErrorCode::ChannelNotFound, "频道不存在"),
            )];
        };
        let old_parent = existing.parent;
        if req.parent_id != 0 && self.channel(req.parent_id).is_none() {
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::ChannelNotFound,
                    "目标父频道不存在",
                ),
            )];
        }
        if req.parent_id == req.channel_id {
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::InvalidArgument,
                    "不能把频道移到自己里面",
                ),
            )];
        }
        // 防成环：目标不能是自己的子孙（含自己，上面那条已经挡了）。
        if req.parent_id != 0 && self.is_within(req.parent_id, req.channel_id) {
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::InvalidArgument,
                    "不能把频道移到自己的子频道里",
                ),
            )];
        }
        let target_depth = if req.parent_id == 0 {
            1
        } else {
            self.depth_of(req.parent_id) + 1
        };
        let height = self.subtree_height(req.channel_id);
        let deepest = target_depth + height - 1;
        if deepest > MAX_CHANNEL_DEPTH {
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::InvalidArgument,
                    &format!("移过去会有 {deepest} 层，最多 {MAX_CHANNEL_DEPTH} 层"),
                ),
            )];
        }

        if old_parent != req.parent_id
            && let Some(error) = self.sibling_name_conflict(
                req.parent_id,
                &existing.name,
                Some(req.channel_id),
                request_id,
            )
        {
            return vec![Action::send(session_id, error)];
        }

        // 落点：先按「不含自己」的兄弟算，越界就夹到末尾。
        let mut order: Vec<ChannelId> = self
            .children_of(req.parent_id)
            .into_iter()
            .filter(|id| *id != req.channel_id)
            .collect();
        let position = (req.position as usize).min(order.len());
        order.insert(position, req.channel_id);
        self.renumber(req.parent_id, &order);
        if old_parent != req.parent_id {
            let old_order = self.children_of(old_parent);
            self.renumber(old_parent, &old_order);
        }
        *job = self.commit_channel_change(req.channel_id, "move", session_id, request_id);

        // 广播受影响的每一个频道：客户端按 id 覆盖，所以兄弟的 position 变化也要发，
        // 否则它那边的顺序会和服务器的顺序不一致。
        let mut affected: Vec<ChannelId> = order.clone();
        if old_parent != req.parent_id {
            affected.extend(self.children_of(old_parent));
        }
        affected.sort_unstable();
        affected.dedup();
        let mut actions = Vec::new();
        for id in affected {
            if let Some(state) = self.channel_state(id) {
                actions.extend(self.broadcast_channel_msg(&Kind::ChannelUpdated(
                    pb::ChannelUpdated {
                        channel: Some(state),
                    },
                )));
            }
        }
        actions
    }

    /// 删除频道（连同子树）。需要 `MANAGE_CHANNEL`。
    fn on_delete_channel(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        req: pb::DeleteChannel,
        job: &mut Option<ControlJob>,
    ) -> Vec<Action> {
        if let Some(actions) = self.require(session_id, request_id, perms::MANAGE_CHANNEL) {
            return actions;
        }
        let Some(existing) = self.channel(req.channel_id) else {
            return vec![Action::send(
                session_id,
                error_reply(request_id, pb::ErrorCode::ChannelNotFound, "频道不存在"),
            )];
        };
        let parent = existing.parent;
        let doomed = self.subtree_of(req.channel_id);
        let occupied: usize = doomed
            .iter()
            .filter_map(|id| self.channel(*id))
            .map(|channel| channel.members.len())
            .sum();
        // 有人就拒绝，而不是静默把人挪走：那是权限系统里最容易挨骂的行为。
        if occupied > 0 {
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::Conflict,
                    &format!("这个频道里还有 {occupied} 个人，先把他们移到别的频道再删"),
                ),
            )];
        }
        let joinable_left = self
            .channels()
            .values()
            .filter(|channel| !doomed.contains(&channel.id) && !channel.is_container())
            .count();
        if joinable_left == 0 {
            return vec![Action::send(
                session_id,
                error_reply(
                    request_id,
                    pb::ErrorCode::Conflict,
                    "这是最后一个能进的频道，删了就没地方说话了",
                ),
            )];
        }

        for id in &doomed {
            self.channels.remove(id);
        }
        let order = self.children_of(parent);
        self.renumber(parent, &order);
        *job = self.commit_channel_change(req.channel_id, "delete", session_id, request_id);

        let mut actions = Vec::new();
        // 先发删除，再发兄弟的新位置：客户端按顺序处理，中间不会出现「顺序错了」的一瞬。
        for id in &doomed {
            actions.extend(
                self.broadcast_channel_msg(&Kind::ChannelRemoved(pb::ChannelRemoved {
                    channel_id: *id,
                })),
            );
        }
        for id in order {
            if let Some(state) = self.channel_state(id) {
                actions.extend(self.broadcast_channel_msg(&Kind::ChannelUpdated(
                    pb::ChannelUpdated {
                        channel: Some(state),
                    },
                )));
            }
        }
        actions
    }
}

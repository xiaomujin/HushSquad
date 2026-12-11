//! 频道和成员状态在界面上的投影。

use std::collections::BTreeMap;

use client_core::Client;

use super::SPEAKING_WINDOW_MS;
use crate::host::{ChannelView, LocalSettings, MemberView};

/// 频道树（扁平表，前端按 `parent` 拼）。
pub(super) fn channel_views(client: &Client) -> Vec<ChannelView> {
    let roster = client.roster();
    let mut counts: BTreeMap<u32, u32> = BTreeMap::new();
    for member in roster.members().values() {
        *counts.entry(member.channel_id).or_default() += 1;
    }
    roster
        .channels()
        .values()
        .map(|channel| ChannelView {
            id: channel.id,
            parent: channel.parent,
            name: channel.name.clone(),
            position: channel.position,
            max_users: channel.max_users,
            flags: channel.flags,
            members: counts.get(&channel.id).copied().unwrap_or(0),
        })
        .collect()
}

/// 成员表（含本机设置与「在说话」）。
pub(super) fn member_views(
    client: &Client,
    settings: &LocalSettings,
    last_voice: &BTreeMap<u32, u64>,
    now: u64,
) -> Vec<MemberView> {
    let roster = client.roster();
    let mut views: Vec<MemberView> = roster
        .members()
        .values()
        .map(|member| {
            let local = settings
                .users
                .get(&member.user_id)
                .copied()
                .unwrap_or_default();
            let is_self = member.user_id == roster.self_user_id();
            MemberView {
                user_id: member.user_id,
                name: member.name.clone(),
                channel_id: member.channel_id,
                self_mute: if is_self {
                    settings.muted
                } else {
                    member.self_mute
                },
                self_deaf: if is_self {
                    settings.deafened
                } else {
                    member.self_deaf
                },
                mute: local.mute,
                solo: local.solo,
                server_mute: member.server_mute,
                volume: local.volume,
                speaking: last_voice
                    .get(&member.sender_id)
                    .is_some_and(|at| now.saturating_sub(*at) <= SPEAKING_WINDOW_MS),
            }
        })
        .collect();
    views.sort_unstable_by_key(|member| member.user_id);
    views
}

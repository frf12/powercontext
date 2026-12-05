// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! 会话内复用准备结果（RFC 2199：新用户消息最多触发一次准备，工具续写精确重放）。
//!
//! 状态按 Scope + 重放会话 ID 分区；没有会话 ID 的请求
//! 不读也不写这里，不会继承任何旧注入。会话内用"消息锚点"（截至最后一条用户消息的原始消息摘要）
//! 区分工具续写（锚点相同 → 重放同一内容）和新的用户消息（锚点变化 → 准备一次）。
//! 锚点只在同一重放会话内比较，不用作会话身份。

use crate::turn_message::last_user_index;
use pc_gateway_protocol::CanonicalRequest;
use std::collections::hash_map::DefaultHasher;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::sync::Mutex;

/// 条目总上限与每个会话的锚点上限：超出后按写入顺序淘汰最旧的条目。
const MAX_ENTRIES: usize = 1024;
const MAX_ANCHORS_PER_CONVERSATION: usize = 8;

/// 一次准备的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreparedBlock {
    pub block: String,
}

struct Entry {
    scope_id: String,
    conversation_id: String,
    anchor: u64,
    /// `None` 表示 Core 返回空上下文：同样复用，不重复检索。
    prepared: Option<PreparedBlock>,
}

#[derive(Default)]
pub(crate) struct ReplayCache {
    entries: Mutex<VecDeque<Entry>>,
}

/// 消息锚点：截至最后一条用户消息（含）的原始消息摘要；没有用户消息时为 `None`。
pub(crate) fn message_anchor(request: &CanonicalRequest) -> Option<u64> {
    let last_user = last_user_index(request)?;
    let prefix = serde_json::to_string(&request.messages[..=last_user]).ok()?;
    let mut hasher = DefaultHasher::new();
    prefix.hash(&mut hasher);
    Some(hasher.finish())
}

impl ReplayCache {
    /// 同一会话、同一锚点的结果：`Some(None)` 表示已知为空，`None` 表示需要准备。
    pub(crate) fn get(
        &self,
        scope_id: &str,
        conversation_id: &str,
        anchor: u64,
    ) -> Option<Option<PreparedBlock>> {
        let entries = lock(&self.entries);
        entries
            .iter()
            .find(|e| {
                e.scope_id == scope_id && e.conversation_id == conversation_id && e.anchor == anchor
            })
            .map(|e| e.prepared.clone())
    }

    /// 写入一个锚点的结果（put-if-absent）：已有同一锚点时保留先写入的值并返回它，保证同一锚点只有
    /// 一种注入内容。同一会话的不同锚点并存、不互相替换，上一回合迟到完成的准备不会挤掉当前回合。
    pub(crate) fn put_if_absent(
        &self,
        scope_id: &str,
        conversation_id: &str,
        anchor: u64,
        prepared: Option<PreparedBlock>,
    ) -> Option<PreparedBlock> {
        let mut entries = lock(&self.entries);
        if let Some(existing) = entries.iter().find(|e| {
            e.scope_id == scope_id && e.conversation_id == conversation_id && e.anchor == anchor
        }) {
            return existing.prepared.clone();
        }
        let same_conversation =
            |e: &Entry| e.scope_id == scope_id && e.conversation_id == conversation_id;
        if entries.iter().filter(|e| same_conversation(e)).count() >= MAX_ANCHORS_PER_CONVERSATION {
            if let Some(oldest) = entries.iter().position(same_conversation) {
                entries.remove(oldest);
            }
        }
        if entries.len() >= MAX_ENTRIES {
            entries.pop_front();
        }
        entries.push_back(Entry {
            scope_id: scope_id.into(),
            conversation_id: conversation_id.into(),
            anchor,
            prepared: prepared.clone(),
        });
        prepared
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(text: &str) -> Option<PreparedBlock> {
        Some(PreparedBlock { block: text.into() })
    }

    #[tokio::test(start_paused = true)]
    async fn long_tool_loops_keep_the_first_block_and_empty_result() {
        let cache = ReplayCache::default();
        cache.put_if_absent("s", "c", 1, block("historical content"));
        cache.put_if_absent("s", "empty", 1, None);
        tokio::time::advance(std::time::Duration::from_secs(30 * 60)).await;
        assert_eq!(cache.get("s", "c", 1), Some(block("historical content")));
        assert_eq!(cache.get("s", "empty", 1), Some(None));
    }

    #[test]
    fn entries_are_capacity_bounded() {
        let cache = ReplayCache::default();
        cache.put_if_absent("s", "c", 1, block("x"));
        assert_eq!(cache.get("s", "c", 1), Some(block("x")));
        for i in 0..=MAX_ENTRIES {
            cache.put_if_absent("s", &format!("c{i}"), 1, None);
        }
        assert_eq!(cache.get("s", "c0", 1), None, "the oldest entry is evicted");
        assert_eq!(cache.get("s", &format!("c{MAX_ENTRIES}"), 1), Some(None));
    }

    #[test]
    fn the_first_value_for_an_anchor_wins() {
        let cache = ReplayCache::default();
        assert_eq!(
            cache.put_if_absent("s", "c", 1, block("first")),
            block("first")
        );
        assert_eq!(
            cache.put_if_absent("s", "c", 1, block("second")),
            block("first")
        );
    }

    #[test]
    fn conversations_and_scopes_are_isolated() {
        let cache = ReplayCache::default();
        cache.put_if_absent("s", "a", 1, block("a"));
        assert_eq!(cache.get("s", "b", 1), None);
        assert_eq!(cache.get("other", "a", 1), None);
    }

    #[test]
    fn anchors_of_one_conversation_coexist_within_a_bound() {
        let cache = ReplayCache::default();
        cache.put_if_absent("s", "c", 2, block("current"));
        // A late completion for an earlier anchor must not replace the current one.
        cache.put_if_absent("s", "c", 1, block("late"));
        assert_eq!(cache.get("s", "c", 2), Some(block("current")));
        assert_eq!(cache.get("s", "c", 1), Some(block("late")));
        for anchor in 10..(10 + MAX_ANCHORS_PER_CONVERSATION as u64) {
            cache.put_if_absent("s", "c", anchor, None);
        }
        assert_eq!(
            cache.get("s", "c", 2),
            None,
            "the conversation keeps its newest anchors"
        );
    }
}

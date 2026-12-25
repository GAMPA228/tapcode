//! Codex 的對話歷史：rollout 檔首的工作目錄、建立時間、是不是你自己開的執行緒，以及你的第一句話；以及最近
//! 用過的工作目錄（新增專案時建議的資料夾）。
//! FarDock 修改：支援首句出現在大型專案指示與環境紀錄之後的 rollout。

use super::rollout;
use crate::{
    harness::Head,
    history::{contains, first_prompt, PROMPT},
    native::{modified_ms, session_uuid},
    transcript::{for_each_line, keep_head, parse_timestamp, LINE_LIMIT},
};
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{BufReader, Read},
    path::{Path, PathBuf},
};

// 一般只讀到首句；整段檔首最多讀取逐字稿一行的預算（8 MiB），不按檔案大小配置記憶體。
const HEAD_LIMIT: u64 = LINE_LIMIT as u64;

// Old / imported rollouts may have no UI events. Accept only user text, never
// tool outputs, environment instructions or a compacted context summary.
fn response_prompt(payload: &Value) -> Option<String> {
    if payload["role"] != "user" || payload["type"] != "message" {
        return None;
    }
    let content = &payload["content"];
    let text = content
        .as_str()
        .or_else(|| {
            content.as_array()?.iter().find_map(|part| {
                if !matches!(part["type"].as_str(), Some("text" | "input_text")) {
                    return None;
                }
                part["text"].as_str().filter(|s| !s.trim().is_empty())
            })
        })?
        .trim();
    if text.is_empty()
        || rollout::INJECTED
            .iter()
            .any(|prefix| text.starts_with(prefix))
        || text.starts_with("<permissions instructions>")
        || text.starts_with("Another language model started to solve this problem")
    {
        return None;
    }
    Some(keep_head(text, PROMPT))
}

/// Codex 檔首：session_meta 的工作目錄、建立時間與執行緒來源，以及第一個使用者提示詞
/// （由 Codex 解析器判斷，不含 CLI 注入的上下文）。子代理讀到 session_meta 就停止。
pub fn head(path: &Path, len: u64) -> Head {
    let mut head = Head::default();
    let Ok(file) = File::open(path) else {
        return head;
    };
    let mut parser = rollout::Parser::new(None);
    let mut events = Vec::new();
    let mut fallback = None;
    let expected = path
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(rollout::rollout_id);
    let mut reader = BufReader::new(file.take(len.min(HEAD_LIMIT)));
    let scan = for_each_line(&mut reader, LINE_LIMIT, |line| {
        // 檔首多是大型的指示與環境紀錄，只解析可能相關的行。
        let relevant = contains(line, b"\"session_meta\"")
            || contains(line, b"\"user_message\"")
            || contains(line, b"\"UserMessage\"")
            || (fallback.is_none()
                && contains(line, b"\"response_item\"")
                && contains(line, b"\"user\""))
            || ((head.cwd.is_none() || head.created_at.is_none())
                && contains(line, b"\"turn_context\""));
        if !relevant {
            return true;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            return true;
        };
        if value["type"] == "response_item" {
            if fallback.is_none() {
                fallback = response_prompt(&value["payload"]);
            }
            return true;
        }
        if value["type"].as_str() == Some("session_meta") {
            let meta = &value["payload"];
            let native_id = meta["id"].as_str().or_else(|| meta["session_id"].as_str());
            if rollout::side_thread(meta)
                || expected
                    .as_ref()
                    .zip(native_id)
                    .is_some_and(|(expected, id)| session_uuid(id).as_ref() != Some(expected))
            {
                head.hidden = true;
                return false;
            }
            head.cwd = head.cwd.take().or_else(|| {
                meta["cwd"]
                    .as_str()
                    .filter(|cwd| !cwd.is_empty())
                    .map(String::from)
            });
            head.created_at = head
                .created_at
                .or_else(|| meta["timestamp"].as_str().and_then(parse_timestamp));
        }
        if head.cwd.is_none() && value["type"].as_str() == Some("turn_context") {
            head.cwd = value["payload"]["cwd"]
                .as_str()
                .filter(|cwd| !cwd.is_empty())
                .map(String::from);
        }
        if head.created_at.is_none() {
            head.created_at = value["timestamp"].as_str().and_then(parse_timestamp);
        }
        if head.prompt.is_none() {
            events.clear();
            parser.value(&value, &mut events);
            head.prompt = first_prompt(&events);
        }
        head.prompt.is_none() || head.cwd.is_none()
    });
    // 尚未寫完的首句、短讀或讀取失敗都要允許下次重新整理。
    let exhausted = scan.is_ok() && len >= HEAD_LIMIT && reader.get_ref().limit() == 0;
    if !head.hidden && head.prompt.is_none() && scan.is_ok() {
        head.prompt = fallback;
    }
    head.settled = head.hidden || (head.cwd.is_some() && head.prompt.is_some()) || exhausted;
    head
}

const ROLLOUTS: usize = 200;
const FIRST_LINE: u64 = 1024 * 1024;

/// 最近用過的工作目錄（新增專案時建議的資料夾）：`sessions/YYYY/MM/DD/rollout-*.jsonl` 依名稱由新到舊取
/// 200 個，第一行是 `session_meta`，其中有工作目錄；時間取檔案修改時間。
pub fn recent_cwds(root: &Path) -> Vec<(String, u64)> {
    let mut files = Vec::new();
    'years: for year in children(root, true) {
        for month in children(&year, true) {
            for day in children(&month, true) {
                for file in children(&day, false) {
                    let name = file.file_name().and_then(|name| name.to_str());
                    if !name.is_some_and(|name| {
                        name.starts_with("rollout-") && name.ends_with(".jsonl")
                    }) {
                        continue;
                    }
                    files.push(file);
                    if files.len() == ROLLOUTS {
                        break 'years;
                    }
                }
            }
        }
    }
    files
        .into_iter()
        .filter_map(|path| {
            let metadata = fs::metadata(&path).ok()?;
            let cwd = codex_cwd(&path)?;
            Some((cwd, modified_ms(&metadata).unwrap_or(0)))
        })
        .collect()
}

fn codex_cwd(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut cwd = None;
    let _ = for_each_line(
        BufReader::new(file.take(FIRST_LINE)),
        FIRST_LINE as usize,
        |line| {
            cwd = serde_json::from_slice::<Value>(line)
                .ok()
                .filter(|value| value["type"] == "session_meta")
                .and_then(|value| {
                    value["payload"]["cwd"]
                        .as_str()
                        .filter(|cwd| !cwd.is_empty())
                        .map(String::from)
                });
            false
        },
    );
    cwd
}

/// 依名稱由大到小排列的子項目（資料夾或檔案）。
fn children(directory: &Path, directories: bool) -> Vec<PathBuf> {
    let mut paths = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry.file_type().is_ok_and(|kind| {
                if directories {
                    kind.is_dir()
                } else {
                    kind.is_file()
                }
            })
        })
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    paths.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    paths
}

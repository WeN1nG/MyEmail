//! 智能分析提示（新邮件总结钩子）的纯函数与常量。
//!
//! 合并到统一「邮件 AI 分析」管线后，提示词与解析在 [`crate::mail_ai`]；
//! 本模块只保留摘要清洗与 `meta.ai_smart_summary_done` 的 id 列表工具。
//! 不碰网络与数据库，可脱离运行时单测；队列状态机在 `me-sync`。

/// 通知正文上限（字符）；也是清洗后的摘要长度上限。
pub const MAX_SUMMARY_CHARS: usize = 200;
/// `meta.ai_smart_summary_done` 最多保留的已总结 id 数（FIFO 淘汰最旧）。
pub const DONE_CAP: usize = 500;

/// 清洗模型输出：去掉代码块围栏行、逐行压缩空白、合并连续空行、去首尾空白，
/// 最后截到 [`MAX_SUMMARY_CHARS`]。结果为空表示生成失败（调用方不写 done、不发事件）。
pub fn sanitize_summary(raw: &str) -> String {
    sanitize_summary_with_limit(raw, MAX_SUMMARY_CHARS)
}

/// 同 [`sanitize_summary`]，但长度上限可指定（精简重试时用 100）。
pub fn sanitize_summary_with_limit(raw: &str, limit: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            continue;
        }
        let collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            if lines.last().is_none_or(String::is_empty) {
                continue;
            }
            lines.push(String::new());
        } else {
            lines.push(collapsed);
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let joined = lines.join("\n");
    crate::truncate_chars(joined.trim(), limit)
}

/// 解析 `meta.ai_smart_summary_done`：JSON 数组 → 去重保序（FIFO，最旧在前），
/// 超过 [`DONE_CAP`] 时保留最新的那一截。非法内容一律当作空表（不让坏数据卡住钩子）。
pub fn parse_done_ids(raw: &str) -> Vec<i64> {
    let Ok(ids) = serde_json::from_str::<Vec<i64>>(raw.trim()) else {
        return Vec::new();
    };
    let mut out: Vec<i64> = Vec::new();
    for id in ids {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    if out.len() > DONE_CAP {
        let drop = out.len() - DONE_CAP;
        out.drain(0..drop);
    }
    out
}

/// 追加一个已总结 id：已存在则忽略，超出 [`DONE_CAP`] 时淘汰最旧的一条。
pub fn push_done_id(ids: &mut Vec<i64>, id: i64) {
    if ids.contains(&id) {
        return;
    }
    ids.push(id);
    if ids.len() > DONE_CAP {
        let drop = ids.len() - DONE_CAP;
        ids.drain(0..drop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_fences_collapses_whitespace_and_truncates() {
        let raw = "```text\n  ·  王经理：  明天开会  \n\n\n\n· 李经理：  周五截止  \n```";
        assert_eq!(
            sanitize_summary(raw),
            "· 王经理： 明天开会\n\n· 李经理： 周五截止"
        );

        let long = "摘".repeat(MAX_SUMMARY_CHARS + 20);
        let cleaned = sanitize_summary(&long);
        assert_eq!(cleaned.chars().count(), MAX_SUMMARY_CHARS + 1);
        assert!(cleaned.ends_with('…'));

        assert_eq!(sanitize_summary("   \n\n```\n```  "), "");
    }

    #[test]
    fn sanitize_with_custom_limit_for_compact_retry() {
        let long = "摘".repeat(150);
        let cleaned = sanitize_summary_with_limit(&long, 100);
        assert_eq!(cleaned.chars().count(), 101);
        assert!(cleaned.ends_with('…'));
    }

    #[test]
    fn done_ids_parse_and_push_dedup_with_fifo_cap() {
        assert_eq!(parse_done_ids("not json"), Vec::<i64>::new());
        assert_eq!(parse_done_ids("[3,1,3,2]"), vec![3, 1, 2]);

        let mut ids: Vec<i64> = (0..DONE_CAP as i64).collect();
        push_done_id(&mut ids, 7); // 已存在：不动
        assert_eq!(ids.len(), DONE_CAP);
        assert_eq!(ids.first(), Some(&0));
        push_done_id(&mut ids, 9999); // 新增：淘汰最旧的 0
        assert_eq!(ids.len(), DONE_CAP);
        assert_eq!(ids.first(), Some(&1));
        assert_eq!(ids.last(), Some(&9999));

        let raw = serde_json::to_string(&ids).unwrap();
        let parsed = parse_done_ids(&raw);
        assert_eq!(parsed, ids);
    }
}

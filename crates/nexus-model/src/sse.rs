//! SSE（Server-Sent Events）行级解析：协议无关的纯函数与增量收集器。
//!
//! OpenAI 与 Anthropic 的事件载荷格式不同（在各自 provider 内归一），
//! 但行级解析规则一致：`data:` 前缀、空行结束事件、`:` 注释行、
//! `[DONE]` 终止标记（OpenAI 特有；Anthropic 流以连接关闭结束）。

/// 增量 SSE 行解析器：逐行喂入，事件完整时返回载荷。
///
/// 用法：对响应流每行调用 [`push_line`](Self::push_line)，
/// 返回 `Some(payload)` 表示一个完整事件（多行 data 已按规范以 `\n` 拼接）；
/// 遇 `data: [DONE]` 后 [`is_done`](Self::is_done) 为 true；
/// 流结束时用 [`finish`](Self::finish) 冲刷未完成的尾部事件。
#[derive(Debug, Default)]
pub struct SseStreamParser {
    current: Option<String>,
    done: bool,
}

impl SseStreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// 是否已收到 `[DONE]` 终止标记。
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// 喂入一行（可带或不带换行符）。返回 `Some(payload)` 当且仅当
    /// 空行刷新了一个带 data 的完整事件。
    pub fn push_line(&mut self, line: &str) -> Option<String> {
        if self.done {
            return None;
        }
        // 同时剥掉 \r\n：read_line 保留换行符，lines() 不带，两者都要能喂。
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            return self.current.take();
        }
        if line.starts_with(':') {
            return None; // 注释行（keep-alive 心跳等）
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let payload = rest.strip_prefix(' ').unwrap_or(rest);
            if payload == "[DONE]" {
                self.done = true;
                self.current = None; // 未完成的尾部事件按终止语义丢弃
                return None;
            }
            match &mut self.current {
                Some(buf) => {
                    buf.push('\n');
                    buf.push_str(payload);
                }
                None => self.current = Some(payload.to_owned()),
            }
        }
        // 其余字段（event: / id: / retry:）对行级解析透明，忽略。
        None
    }

    /// 流结束：冲刷未完成的尾部事件（文本不以空行结尾时）。
    pub fn finish(&mut self) -> Option<String> {
        self.current.take()
    }
}

/// 解析完整 SSE 文本块为事件载荷列表（不含 `[DONE]` 标记本身）。
pub fn parse_sse(text: &str) -> Vec<String> {
    let mut parser = SseStreamParser::new();
    let mut events = Vec::new();
    for line in text.lines() {
        if let Some(payload) = parser.push_line(line) {
            events.push(payload);
        }
        if parser.is_done() {
            break;
        }
    }
    if let Some(tail) = parser.finish() {
        events.push(tail);
    }
    events
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ⑲ SSE 解析器：多事件、多行 data、[DONE]、坏行、尾事件冲刷。
    #[test]
    fn test19_sse_parser() {
        // 多事件 + 注释行 + 其他字段忽略
        let text = ": ping\nevent: message\nid: 7\ndata: {\"a\":1}\n\ndata: {\"b\":2}\n\n";
        assert_eq!(parse_sse(text), vec!["{\"a\":1}", "{\"b\":2}"]);

        // [DONE] 终止：其后内容不再解析
        let text = "data: {\"a\":1}\n\ndata: [DONE]\n\ndata: {\"ignored\":true}\n\n";
        assert_eq!(parse_sse(text), vec!["{\"a\":1}"]);

        // 多行 data 以 \n 拼接；`data:` 后无空格也接受
        let text = "data:line1\ndata: line2\n\n";
        assert_eq!(parse_sse(text), vec!["line1\nline2"]);

        // 尾部未完成事件（无结尾空行）由 finish 冲刷
        let text = "data: tail\n";
        assert_eq!(parse_sse(text), vec!["tail"]);

        // 增量收集器：[DONE] 丢弃未完成的尾部事件并置 is_done
        let mut p = SseStreamParser::new();
        assert_eq!(p.push_line("data: partial"), None);
        assert!(!p.is_done());
        assert_eq!(p.push_line("data: [DONE]"), None);
        assert!(p.is_done());
        assert_eq!(p.finish(), None);
        // done 后继续喂入无副作用
        assert_eq!(p.push_line("data: late"), None);
    }
}

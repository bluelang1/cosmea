//! A small, bounded parser for the server-sent events of `/v1/stream` (the `text/event-stream`
//! format: `field: value` lines, a blank line ends an event, `:` starts a comment). A line
//! longer than [`MAX_LINE`] or an event's data longer than [`MAX_DATA`] is an error (the
//! connection is dropped and resumed), so a hostile server cannot grow memory without bound.

/// Longest line kept (a change row is about 2.5 KiB).
pub const MAX_LINE: usize = 64 * 1024;
pub const MAX_DATA: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// An event with data (`event` is `message` when the frame named none).
    Event {
        id: Option<String>,
        event: String,
        data: String,
    },
    /// A frame with an `id` and no data (the server's heartbeat carrying the cursor).
    Id(String),
    /// A comment line (`: ready`, `: heartbeat`).
    Comment,
}

#[derive(Debug, Default)]
pub struct Parser {
    buf: Vec<u8>,
    id: Option<String>,
    event: Option<String>,
    data: Option<String>,
}

impl Parser {
    pub fn new() -> Parser {
        Parser::default()
    }

    /// Feed bytes; returns the complete items they finished.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Item>, String> {
        let mut out = Vec::new();
        for &b in bytes {
            if b == b'\n' {
                let mut line = std::mem::take(&mut self.buf);
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                let line = String::from_utf8(line)
                    .map_err(|_| "the change stream sent a line that is not UTF-8".to_string())?;
                self.line(&line, &mut out)?;
            } else {
                if self.buf.len() >= MAX_LINE {
                    return Err(format!(
                        "the change stream sent a line longer than {MAX_LINE} bytes"
                    ));
                }
                self.buf.push(b);
            }
        }
        Ok(out)
    }

    fn line(&mut self, line: &str, out: &mut Vec<Item>) -> Result<(), String> {
        if line.is_empty() {
            let id = self.id.take();
            let event = self.event.take();
            match self.data.take() {
                Some(data) => out.push(Item::Event {
                    id,
                    event: event.unwrap_or_else(|| "message".into()),
                    data,
                }),
                None => {
                    if let Some(id) = id {
                        out.push(Item::Id(id));
                    }
                }
            }
            return Ok(());
        }
        if line.starts_with(':') {
            out.push(Item::Comment);
            return Ok(());
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "id" => self.id = Some(value.to_string()),
            "event" => self.event = Some(value.to_string()),
            "data" => {
                let d = self.data.get_or_insert_with(String::new);
                if !d.is_empty() {
                    d.push('\n');
                }
                if d.len() + value.len() > MAX_DATA {
                    return Err(format!(
                        "the change stream sent an event larger than {MAX_DATA} bytes"
                    ));
                }
                d.push_str(value);
            }
            // `retry` and unknown fields are ignored (the runner has its own backoff).
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_split_anywhere_come_out_whole() {
        let text = "retry: 3000\n: ready\n\nid: 4\nevent: task.add\ndata: {\"id\":4}\n\n: heartbeat\nid: 9\n\n";
        let mut p = Parser::new();
        let mut items = Vec::new();
        for chunk in text.as_bytes().chunks(3) {
            items.extend(p.push(chunk).unwrap());
        }
        assert_eq!(
            items,
            vec![
                Item::Comment,
                Item::Event {
                    id: Some("4".into()),
                    event: "task.add".into(),
                    data: "{\"id\":4}".into()
                },
                Item::Comment,
                Item::Id("9".into()),
            ]
        );
    }

    #[test]
    fn crlf_lines_and_multi_line_data() {
        let mut p = Parser::new();
        let items = p
            .push(b"event: reset\r\ndata: a\r\ndata: b\r\n\r\n")
            .unwrap();
        assert_eq!(
            items,
            vec![Item::Event {
                id: None,
                event: "reset".into(),
                data: "a\nb".into()
            }]
        );
    }

    #[test]
    fn endless_lines_and_huge_events_are_refused() {
        let mut p = Parser::new();
        assert!(p.push(&vec![b'x'; MAX_LINE + 1]).is_err());
        let mut p = Parser::new();
        let line = format!("data: {}\n", "y".repeat(MAX_LINE - 10));
        p.push(line.as_bytes()).unwrap();
        assert!(p.push(line.as_bytes()).is_err());
    }
}

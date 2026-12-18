#![allow(dead_code)]

/// Every key of a JSON line, in wire order, as `a` and `a.b` for objects
/// and `a[].b` for arrays of objects (each array's first element names its
/// keys). Scans the raw text: `serde_json::Value` keeps no key order.
pub fn wire_key_paths(text: &str) -> Vec<String> {
    enum Frame {
        Obj {
            prefix: String,
            emit: bool,
            key: String,
        },
        Arr {
            path: String,
            index: usize,
            emit: bool,
        },
    }
    let mut out = Vec::new();
    let mut stack: Vec<Frame> = Vec::new();
    let mut last_string: Option<String> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                let mut s = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => s.extend(chars.next()),
                        '"' => break,
                        _ => s.push(c),
                    }
                }
                last_string = Some(s);
                continue;
            }
            ':' => {
                if let (Some(Frame::Obj { prefix, emit, key }), Some(k)) =
                    (stack.last_mut(), last_string.take())
                {
                    if *emit {
                        out.push(format!("{prefix}{k}"));
                    }
                    *key = k;
                }
            }
            '{' | '[' => {
                let (path, emit) = match stack.last() {
                    None => (String::new(), true),
                    Some(Frame::Obj { prefix, emit, key }) => (format!("{prefix}{key}"), *emit),
                    Some(Frame::Arr { path, index, emit }) => {
                        (format!("{path}[]"), *emit && *index == 0)
                    }
                };
                stack.push(if c == '{' {
                    let prefix = if path.is_empty() {
                        path
                    } else {
                        format!("{path}.")
                    };
                    Frame::Obj {
                        prefix,
                        emit,
                        key: String::new(),
                    }
                } else {
                    Frame::Arr {
                        path,
                        index: 0,
                        emit,
                    }
                });
            }
            '}' | ']' => {
                stack.pop();
            }
            ',' => {
                if let Some(Frame::Arr { index, .. }) = stack.last_mut() {
                    *index += 1;
                }
            }
            _ => {}
        }
        last_string = None;
    }
    out
}

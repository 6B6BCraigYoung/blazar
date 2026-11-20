//! Optional second guest frame. Original content always comes from the exact
//! descriptor-backed read that produced the guest archive.
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const COUNT: usize = 8;
const PER_FILE: usize = 16 * 1024;
const TOTAL: usize = 64 * 1024;
const MAX_FRAME: usize = 92 * 1024;
const PREFIX: &[u8] = b"BLAZAR-SHELL-CHANGES ";

#[derive(Default)]
pub(super) struct Originals(Vec<(String, Option<String>)>);

impl Originals {
    pub(super) fn record(&mut self, path: &str, bytes: &[u8]) {
        let text = (bytes.len() <= PER_FILE && !bytes.contains(&0))
            .then(|| std::str::from_utf8(bytes).ok())
            .flatten()
            .map(str::to_owned);
        self.0.push((path.to_owned(), text));
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    files: Vec<File>,
    notice: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    index: usize,
    before_sha256: String,
    after: String,
}

pub(super) fn add_to_report(
    serial: &[u8],
    nonce: &str,
    originals: Option<&Originals>,
    result: &mut Value,
) -> Result<()> {
    let mut frames = serial
        .split(|b| *b == b'\n')
        .filter_map(|s| s.strip_prefix(PREFIX));
    let Some(originals) = originals else {
        ensure!(frames.next().is_none(), "虚拟机返回了未经请求的文件改动");
        return Ok(());
    };
    let line = frames.next().context("虚拟机没有返回本次请求的改动预览")?;
    ensure!(frames.next().is_none(), "虚拟机返回了多份改动预览");
    let body = line
        .strip_suffix(b"\r")
        .unwrap_or(line)
        .strip_prefix(nonce.as_bytes())
        .and_then(|s| s.strip_prefix(b" "))
        .context("虚拟机改动预览标识不符")?;
    ensure!(
        body.len() <= MAX_FRAME.div_ceil(3) * 4,
        "虚拟机改动预览超过上限"
    );
    let bytes = STANDARD.decode(body).context("虚拟机改动预览编码无效")?;
    ensure!(bytes.len() <= MAX_FRAME, "虚拟机改动预览超过上限");
    let frame: Frame = serde_json::from_slice(&bytes).context("虚拟机改动预览格式无效")?;
    ensure!(frame.files.len() <= COUNT, "虚拟机返回了过多改动");
    if let Some(reason) = frame.notice {
        ensure!(frame.files.is_empty(), "虚拟机返回了不完整的改动预览");
        let notice = match reason.as_str() {
            "limit" => {
                "改动超过预览上限。最多 8 个文件，每个文件修改前后各 16 KiB，修改前后各合计 64 KiB。本次未导出文件。"
            }
            "unsupported" => {
                "清单中的改动含删除、链接、权限变化或非 UTF-8 文本等不支持的内容。本次未导出文件。"
            }
            "unavailable" => "虚拟机无法核对完整的文件改动，本次未导出文件。",
            _ => anyhow::bail!("虚拟机改动预览状态无效"),
        };
        result["changes_notice"] = json!(notice);
        result["changes"] = json!([]);
        return Ok(());
    }
    let mut changes = Vec::with_capacity(frame.files.len());
    let (mut total_before, mut total_after) = (0, 0);
    let mut previous = None;
    for file in frame.files {
        ensure!(
            previous.is_none_or(|p| p < file.index),
            "虚拟机改动清单重复或顺序无效"
        );
        previous = Some(file.index);
        let (path, original) = originals
            .0
            .get(file.index)
            .context("虚拟机返回了清单外文件")?;
        let before = original.as_ref().context("虚拟机返回了无法预览的原文件")?;
        ensure!(
            file.before_sha256 == format!("{:x}", Sha256::digest(before.as_bytes())),
            "原文件与本次快照不符"
        );
        ensure!(
            file.after.len() <= PER_FILE.div_ceil(3) * 4,
            "修改后的文件过大"
        );
        let bytes = STANDARD.decode(file.after)?;
        ensure!(
            bytes.len() <= PER_FILE && !bytes.contains(&0),
            "修改后的文件不是可预览文本"
        );
        let after = std::str::from_utf8(&bytes)?;
        ensure!(before != after, "虚拟机返回了未修改的文件");
        total_before += before.len();
        total_after += after.len();
        ensure!(
            total_before <= TOTAL && total_after <= TOTAL,
            "虚拟机改动总量超出范围"
        );
        changes.push(json!({"path":path,"before":before,"after":after}));
    }
    result["changes"] = Value::Array(changes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(nonce: &str, data: &Value) -> String {
        format!(
            "BLAZAR-SHELL-CHANGES {nonce} {}\r\n",
            STANDARD.encode(serde_json::to_vec(data).unwrap())
        )
    }
    fn file(index: usize, before: &str, after: &[u8]) -> Value {
        json!({"index":index, "before_sha256":format!("{:x}", Sha256::digest(before.as_bytes())), "after":STANDARD.encode(after)})
    }
    #[test]
    fn review_requires_the_nonce_and_original_archive_contents_and_uses_no_guest_paths() {
        let mut originals = Originals::default();
        originals.record("real/α.txt", b"before");
        originals.record("discard", b"second");
        let first = file(0, "before", "新\r\n".as_bytes());
        let second = file(1, "second", b"");
        let good = frame("nonce", &json!({"files":[first,second]}));
        let check = |s: &str, originals: Option<&Originals>| -> Result<Value> {
            let mut r = json!({});
            add_to_report(s.as_bytes(), "nonce", originals, &mut r)?;
            Ok(r)
        };
        assert_eq!(
            check(&good, Some(&originals)).unwrap(),
            json!({"changes":[{"path":"real/α.txt","before":"before","after":"新\r\n"},{"path":"discard","before":"second","after":""}]})
        );
        assert_eq!(check("", None).unwrap(), json!({}));
        assert!(check(&good, None).is_err());
        assert!(check("", Some(&originals)).is_err());
        assert!(check(&format!("{good}{good}"), Some(&originals)).is_err());
        assert!(check(&good.replace("nonce", "stale"), Some(&originals)).is_err());
        for invalid in [
            json!({"files":[file(0,"stale",b"a")]}),
            json!({"files":[file(2,"before",b"a")]}),
            json!({"files":[first,first]}),
            json!({"files":[second,first]}),
            json!({"files":[file(0,"before",b"before")]}),
            json!({"files":[file(0,"before",&[0xff])]}),
            json!({"files":[file(0,"before",b"a\0")]}),
            json!({"files":[first],"notice":"limit"}),
            json!({"files":[],"notice":"guest error text"}),
            json!({"files":[{"path":"not-in-manifest","index":0,"before_sha256":"","after":""}]}),
        ] {
            assert!(check(&frame("nonce", &invalid), Some(&originals)).is_err());
        }
        let withheld = check(
            &frame("nonce", &json!({"files":[],"notice":"limit"})),
            Some(&originals),
        )
        .unwrap();
        assert_eq!(withheld["changes"], json!([]));
        assert!(
            withheld["changes_notice"]
                .as_str()
                .unwrap()
                .contains("64 KiB")
        );
    }

    #[test]
    fn largest_legal_review_and_escaped_test_streams_fit_the_serial_limit() {
        let mut originals = Originals::default();
        let before = "a".repeat(PER_FILE);
        let after = vec![b'b'; PER_FILE];
        let mut changes = Vec::new();
        for i in 0..4 {
            originals.record(&format!("registered/{i}"), before.as_bytes());
            changes.push(file(i, &before, &after));
        }
        // Go's JSON encoder can consume six ASCII bytes per input byte in both streams.
        let worst = r#"\u0000"#.repeat(24576);
        let raw =
            format!(r#"{{"exit_code":0,"stdout":"{worst}","stderr":"{worst}","truncated":true}}"#);
        let report = format!("BLAZAR-TEST-RESULT nonce {}\n", STANDARD.encode(raw));
        let serial = format!("{}{}", report, frame("nonce", &json!({"files":changes})));
        assert!(serial.len() < 512 * 1024);
        let mut result = super::super::report(serial.as_bytes(), "nonce").unwrap();
        add_to_report(serial.as_bytes(), "nonce", Some(&originals), &mut result).unwrap();
        assert_eq!(result["changes"].as_array().unwrap().len(), 4);
        for i in 4..9 {
            originals.record(&format!("registered/{i}"), b"a");
            changes.push(file(i, "a", b"b"));
            let mut result = json!({});
            assert!(
                add_to_report(
                    frame("nonce", &json!({"files":changes})).as_bytes(),
                    "nonce",
                    Some(&originals),
                    &mut result
                )
                .is_err()
            );
            assert!(result.get("changes").is_none());
        }
    }
}

//! Optional translation of grabbed text (off unless configured): LibreTranslate (self-hosted or
//! public, optional key), DeepL with your own API key, or StreamTranslator's translator on this PC.
//! Runs on the text-grab worker thread.

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
use windows_core::PCWSTR;

use crate::config::{TranslateProvider, Translate};

/// Windows' display language as a two-letter code ("en", "de"…), the default target.
pub fn ui_language() -> String {
    use windows::Win32::Globalization::GetUserDefaultLocaleName;
    let mut buf = [0u16; 85];
    let n = unsafe { GetUserDefaultLocaleName(&mut buf) };
    let s = String::from_utf16_lossy(&buf[..(n.max(1) - 1) as usize]);
    s.split('-').next().filter(|p| p.len() == 2).unwrap_or("en").to_lowercase()
}

pub fn target(cfg: &Translate) -> String {
    if cfg.provider == TranslateProvider::Local {
        return "en".into();
    }
    let t = cfg.target.trim().to_lowercase();
    if t.is_empty() { ui_language() } else { t }
}

/// StreamTranslator's uninstall entry: the AppId of its normal installer (the test installer has another).
const ST_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{4C7E1B92-3A5D-4F8E-B0C6-57A1D9E2F310}_is1";

fn st_value(name: &str) -> Option<String> {
    let (key, name) = (crate::win::wide(ST_KEY), crate::win::wide(name));
    let mut buf = [0u16; 1024];
    let mut bytes = std::mem::size_of_val(&buf) as u32;
    unsafe { RegGetValueW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), PCWSTR(name.as_ptr()), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut bytes)) }.ok().ok()?;
    Some(String::from_utf16_lossy(&buf[..bytes as usize / 2]).trim_end_matches('\0').to_string())
}

/// 3.5 added `--translate-text`; an older copy would open its window instead.
fn new_enough(version: &str) -> bool {
    let mut parts = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) >= (3, 5)
}

fn stream_translator() -> Result<PathBuf, String> {
    if crate::config::test_mode()
        && let Some(p) = std::env::var_os("FRAMEGRAB_TRANSLATOR")
    {
        return Ok(p.into());
    }
    let (Some(dir), Some(version)) = (st_value("InstallLocation"), st_value("DisplayVersion")) else {
        return Err("StreamTranslator isn't installed".into());
    };
    if !new_enough(&version) {
        return Err(format!("Update StreamTranslator ({version}) to 3.5 or later"));
    }
    Ok(Path::new(&dir).join("StreamTranslator.exe"))
}

/// Runs `StreamTranslator.exe --translate-text`: text in, one JSON line back, then it exits.
fn local(exe: &Path, text: &str, limit: Duration) -> Result<(String, Option<String>), String> {
    let mut child = Command::new(exe)
        .arg("--translate-text")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000) // no console window
        .spawn()
        .map_err(|e| format!("Couldn't start StreamTranslator: {e}"))?;
    let (mut stdin, mut stdout) = (child.stdin.take().expect("piped"), child.stdout.take().expect("piped"));
    let input = text.as_bytes().to_vec();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
        drop(stdin); // end of input
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        let _ = tx.send(out);
    });
    let out = rx.recv_timeout(limit);
    if out.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    parse_reply(&out.map_err(|_| "StreamTranslator took too long".to_string())?)
}

fn parse_reply(out: &str) -> Result<(String, Option<String>), String> {
    // the libraries it loads may print first; the answer is the last JSON line
    let v: serde_json::Value = out.lines().rev().find_map(|l| serde_json::from_str(l.trim()).ok()).ok_or("StreamTranslator didn't answer")?;
    if let Some(e) = v["error"].as_str() {
        return Err(e.to_string());
    }
    let text = v["text"].as_str().ok_or("No translation in the reply")?.to_string();
    Ok((text, v["lang"].as_str().map(String::from)))
}

fn agent() -> ureq::Agent {
    crate::upload::http(20, false)
}

/// Returns (translated text, detected source language if known).
pub fn translate(cfg: &Translate, text: &str) -> Result<(String, Option<String>), String> {
    let to = target(cfg);
    match cfg.provider {
        TranslateProvider::Off => Err("Translation is off".into()),
        // long enough for a cold model load on a slow disk
        TranslateProvider::Local => local(&stream_translator()?, text, Duration::from_secs(90)),
        TranslateProvider::Libre => {
            let base = cfg.url.trim().trim_end_matches('/');
            if !base.starts_with("http") {
                return Err("Set a LibreTranslate URL in Settings".into());
            }
            let mut body = serde_json::json!({ "q": text, "source": "auto", "target": to, "format": "text" });
            if !cfg.key.trim().is_empty() {
                body["api_key"] = serde_json::Value::String(cfg.key.trim().to_string());
            }
            let mut resp = agent().post(&format!("{base}/translate")).header("User-Agent", "Framegrab").send_json(&body).map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            let v: serde_json::Value = resp.body_mut().read_json().map_err(|_| "Unexpected reply from the translator".to_string())?;
            if status != 200 {
                return Err(v["error"].as_str().map(|s| s.to_string()).unwrap_or(format!("Translation failed (HTTP {status})")));
            }
            let out = v["translatedText"].as_str().ok_or("No translation in the reply")?.to_string();
            let src = v["detectedLanguage"]["language"].as_str().map(|s| s.to_string());
            Ok((out, src))
        }
        TranslateProvider::DeepL => {
            let key = cfg.key.trim();
            if key.is_empty() {
                return Err("Add your DeepL API key in Settings".into());
            }
            // Free-plan keys end in ":fx" and use their own host.
            let host = if key.ends_with(":fx") { "https://api-free.deepl.com" } else { "https://api.deepl.com" };
            let body = serde_json::json!({ "text": [text], "target_lang": to.to_uppercase() });
            let mut resp = agent()
                .post(&format!("{host}/v2/translate"))
                .header("User-Agent", "Framegrab")
                .header("Authorization", &format!("DeepL-Auth-Key {key}"))
                .send_json(&body)
                .map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            if status != 200 {
                return Err(format!("Translation failed (HTTP {status})"));
            }
            let v: serde_json::Value = resp.body_mut().read_json().map_err(|_| "Unexpected reply from DeepL".to_string())?;
            let t = &v["translations"][0];
            let out = t["text"].as_str().ok_or("No translation in the reply")?.to_string();
            Ok((out, t["detected_source_language"].as_str().map(|s| s.to_lowercase())))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real thing: `FRAMEGRAB_TEST=1 FRAMEGRAB_TRANSLATOR=<StreamTranslator.exe> cargo test --release local_end_to_end -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn local_end_to_end() {
        let cfg = Translate { provider: TranslateProvider::Local, target: "de".into(), ..Default::default() };
        assert_eq!(target(&cfg), "en");
        for text in ["¿Dónde está la biblioteca?\n\nMañana vamos a jugar otra partida juntos.", "오늘 게임 진짜 재미있었어요", "This is already English and stays as it is."] {
            let t = std::time::Instant::now();
            let r = translate(&cfg, text);
            println!("{:?} in {} ms -> {r:?}", text, t.elapsed().as_millis());
            assert!(r.is_ok());
        }
    }

    /// Reads the installed app's entry, which the end-to-end test skips. Run where StreamTranslator is installed:
    /// `cargo test --release finds_installed_translator -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn finds_installed_translator() {
        let r = stream_translator();
        println!("{r:?}");
        match r {
            Ok(exe) => assert!(exe.is_file(), "{exe:?}"),
            Err(e) => assert!(e.starts_with("Update StreamTranslator ("), "{e}"),
        }
    }

    #[test]
    fn local_replies() {
        assert_eq!(parse_reply("loading\n{\"text\":\"Hi\\nthere\",\"lang\":\"es\"}\r\n"), Ok(("Hi\nthere".into(), Some("es".into()))));
        assert_eq!(parse_reply("{\"error\":\"No translator model yet\"}"), Err("No translator model yet".into()));
        assert!(parse_reply("").is_err());
        assert!(new_enough("3.5.0") && new_enough("4.0") && !new_enough("3.4.9") && !new_enough(""));
        assert!(local(Path::new(r"C:\nowhere\none.exe"), "hola", Duration::from_secs(1)).is_err());
    }
}

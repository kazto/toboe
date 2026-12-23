//! クライアントに要るもの一式（接続先、CA の証明書、端末の証明書と秘密鍵）を、1 つの文字列にしたもの。
//!
//! 環境変数 `TOBOE_CLIENT` で `toboe ctl` に渡す。ファイルを置けない環境や、シークレットを環境変数で渡す環境のため。
//! 形式は `toboe1_` + base64url（パディングなし）の JSON。英数字と `-`、`_` だけなので、引用符なしで書ける。
//!
//! **暗号化ではない。秘密鍵そのものとして扱う。** エラーにも `Debug` にも、中身を出さない。

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

/// 環境変数の名前。引数では受け取らない（`ps` に出るため）。
pub const ENV: &str = "TOBOE_CLIENT";
const PREFIX: &str = "toboe1_";

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    pub url: String,
    pub ca: String,
    pub cert: String,
    pub key: String,
}

impl std::fmt::Debug for Bundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Bundle([redacted])")
    }
}

impl Bundle {
    pub fn encode(&self) -> String {
        let json = serde_json::to_vec(self).expect("strings serialize");
        format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(json))
    }

    /// 貼り付けで入った空白と改行は、無視する。失敗の理由には、中身を含めない。
    pub fn decode(s: &str) -> Result<Self, &'static str> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        let body = s
            .strip_prefix(PREFIX)
            .ok_or("it does not start with toboe1_")?;
        let json = URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|_| "it is damaged or cut off")?;
        serde_json::from_slice(&json).map_err(|_| "it is damaged or cut off")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Bundle {
        Bundle {
            url: "10.0.0.1:8443".into(),
            ca: "CA\n".into(),
            cert: "CERT\n".into(),
            key: "SECRET-KEY\n".into(),
        }
    }

    #[test]
    fn round_trips_even_when_the_paste_was_wrapped() {
        let s = sample().encode();
        assert!(
            s.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
            "{s}"
        );
        assert_eq!(Bundle::decode(&s), Ok(sample()));
        let (a, b) = s.split_at(30);
        assert_eq!(Bundle::decode(&format!(" {a}\n  {b}\r\n")), Ok(sample()));
    }

    #[test]
    fn rejects_damaged_strings_and_never_shows_the_content() {
        let s = sample().encode();
        assert!(Bundle::decode("").is_err());
        assert!(Bundle::decode(&s[7..]).is_err());
        assert!(Bundle::decode(&s[..s.len() - 8]).is_err());
        assert!(!format!("{:?}", sample()).contains("SECRET"));
    }
}

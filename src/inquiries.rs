//! 問い合わせ（設計 6.4）。
//!
//! herdr の `blocked` で「エージェントが返答を待っている」ことは分かるが、何を聞かれているかは
//! 画面から読む。`blocked` になったら、そのときの画面とハッシュを添えて問い合わせを作り（`open`）、
//! クライアントは、画面を見て回答のキーを送る。
//!
//! - `blocked` を抜けたら、`open` の問い合わせはすべて `stale`
//! - `blocked` のまま画面が変わったら（次の許可要求に移った）、今の問い合わせを `stale` にして、新しいものを作る
//! - 回答は、`open` のときだけ。セッションごとのロックの中で `answered` にしてから、送る（compare-and-set）。
//!   送る直前に、画面をもう一度取って、ハッシュが違えば、送らずに `stale`
//! - 問い合わせは、メモリ上だけ。保存しない。画面の内容は、イベントのバッファ（メモリ）にしか入らない

use serde::Serialize;

use crate::runtime::ChoiceOption;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InquiryStatus {
    Open,
    Answered,
    Stale,
}

impl InquiryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Answered => "answered",
            Self::Stale => "stale",
        }
    }
}

/// 回答してから、同じ画面で新しい問い合わせを作らない時間。回答が効いて、エージェントが
/// `blocked` を抜けるまでの間に、同じ画面から、問い合わせが作り直されないようにする。
pub const ANSWER_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// 1 セッションが覚えておく、終わった問い合わせの数。
pub const KEEP_CLOSED: usize = 20;

#[derive(Clone, Debug)]
pub struct InquiryRec {
    pub id: String,
    pub status: InquiryStatus,
    pub screen: String,
    pub hash: [u8; 32],
    /// 構造化された選択肢（ACP）。
    pub options: Vec<ChoiceOption>,
    pub created_at: OffsetDateTime,
    /// 回答した時刻。
    pub answered_at: Option<std::time::Instant>,
}

/// API で返す問い合わせ。
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct InquiryView {
    pub id: String,
    pub status: InquiryStatus,
    pub screen: String,
    pub screen_hash: String,
    /// ACP の選択肢。`option_id` で回答する。画面を読む実行基盤では、出さない。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ChoiceOption>,
    pub created_at: String,
}

pub fn hex(hash: &[u8; 32]) -> String {
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

impl InquiryRec {
    pub fn new(screen: String, hash: [u8; 32], options: Vec<ChoiceOption>) -> Self {
        Self {
            id: format!("inq_{}", uuid::Uuid::now_v7().simple()),
            status: InquiryStatus::Open,
            screen,
            hash,
            options,
            created_at: OffsetDateTime::now_utc(),
            answered_at: None,
        }
    }

    pub fn view(&self) -> InquiryView {
        InquiryView {
            id: self.id.clone(),
            status: self.status,
            screen: self.screen.clone(),
            screen_hash: hex(&self.hash),
            options: self.options.clone(),
            created_at: self
                .created_at
                .format(&Rfc3339)
                .expect("a timestamp formats as rfc3339"),
        }
    }
}

/// 問い合わせの ID の形（`inq_` と、小文字と数字の 8〜64 文字）。
pub fn is_inquiry_id(s: &str) -> bool {
    s.strip_prefix("inq_").is_some_and(|rest| {
        (8..=64).contains(&rest.len())
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

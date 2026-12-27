use chrono::{DateTime, Local, NaiveDate};
use serde::Deserialize;

/// A memo as returned by `GET /api/memos`. Only the fields this app uses are listed.
#[derive(Debug, Deserialize, Clone)]
pub struct Memo {
    #[serde(default)]
    pub content: String,
    #[serde(default, rename = "createTime")]
    pub create_time: Option<String>,
    #[serde(default, rename = "displayTime")]
    pub display_time: Option<String>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    /// Older releases name the attachment list `resources`.
    #[serde(default)]
    pub resources: Vec<Attachment>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct Attachment {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default, rename = "type")]
    pub mime_type: String,
}

impl Attachment {
    pub fn is_image(&self) -> bool {
        self.mime_type.starts_with("image/")
    }
}

impl Memo {
    /// Display time if present, otherwise creation time, converted to local time.
    pub fn timestamp(&self) -> Option<DateTime<Local>> {
        let s = self.display_time.as_deref().or(self.create_time.as_deref())?;
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|t| t.with_timezone(&Local))
    }

    /// Creation time as Unix seconds (used to stop paging early).
    pub fn created_secs(&self) -> Option<i64> {
        self.create_time
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.timestamp())
    }

    /// Tags written in the body as `#name` (no duplicates, in order of appearance).
    pub fn tags(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for tok in self.content.split_whitespace() {
            if let Some(rest) = tok.strip_prefix('#') {
                let name = rest.trim_end_matches(|c: char| {
                    !c.is_alphanumeric() && c != '/' && c != '_' && c != '-'
                });
                if !name.is_empty() && !out.iter().any(|t| t == name) {
                    out.push(name.to_string());
                }
            }
        }
        out
    }

    pub fn local_date(&self) -> Option<NaiveDate> {
        self.timestamp().map(|t| t.date_naive())
    }

    pub fn attachments_all(&self) -> Vec<&Attachment> {
        self.attachments.iter().chain(self.resources.iter()).collect()
    }
}

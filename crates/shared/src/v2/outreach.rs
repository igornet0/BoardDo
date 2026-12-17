//! Telegram outreach: communities, leads, qualification, drafts, CRM stages.
//!
//! Lawful by construction:
//! - communities come only from links the operator provides (Telegram has no
//!   public search API and bots can not list members of foreign groups);
//! - a lead keeps the minimum needed to talk to it, with provenance;
//! - a public username is *not* consent: a bot can DM only a user who
//!   started it (inbound) — see [`ConsentStatus::allows_dm`];
//! - qualification never infers sensitive categories (health, religion,
//!   politics, ethnicity, sexuality, union membership, criminal record);
//! - every outbound text is a draft the owner approves before sending.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Appended to every bot DM so the recipient can stop further messages.
pub const OPT_OUT_FOOTER: &str =
    "\n\n— Чтобы больше не получать сообщения, ответьте «стоп» / reply STOP.";

/// Max approved sends per bot connection per UTC day.
pub const DAILY_SEND_CAP: u32 = 20;
/// Max messages into one group per minute (Telegram's own limit is 20/min).
pub const GROUP_SENDS_PER_MINUTE: u32 = 20;
/// A lead that has not replied receives at most this many messages.
pub const MAX_UNANSWERED_MESSAGES: u32 = 1;
/// Stored public snippets are cut to this many chars (data minimisation).
pub const MAX_SNIPPET_CHARS: usize = 280;

// ── campaigns ────────────────────────────────────────────────────────────

/// One outreach effort: a product, the audience it targets and the bot used.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OutreachCampaign {
    pub id: Uuid,
    pub name: String,
    pub product: String,
    /// Audience in natural language; parsed into `criteria`.
    pub audience: String,
    pub criteria: QualificationCriteria,
    /// Telegram bot connection (type `telegram`) used for sending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_username: Option<String>,
    /// Goal run the campaign reports to; enables the CRM (`marketing_leads`) hand-off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<Uuid>,
    /// Money spent on this campaign (ads, tools), for CAC.
    pub spend: f64,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

/// A public message seen in a community (bot member update or operator paste).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OutreachPost {
    pub id: Uuid,
    pub campaign_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub community_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_username: Option<String>,
    pub author_name: String,
    /// Cut to [`MAX_SNIPPET_CHARS`].
    pub snippet: String,
    /// `https://t.me/<group>/<message_id>` or `bot_update:<connection>:<update_id>`.
    pub source: String,
    pub seen_at: DateTime<Utc>,
}

// ── communities ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommunityKind {
    PublicChannel,
    PublicGroup,
    Bot,
    Unknown,
}

impl CommunityKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PublicChannel => "public_channel",
            Self::PublicGroup => "public_group",
            Self::Bot => "bot",
            Self::Unknown => "unknown",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "public_channel" | "channel" => Self::PublicChannel,
            "public_group" | "group" | "supergroup" => Self::PublicGroup,
            "bot" => Self::Bot,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OutreachCommunity {
    pub id: Uuid,
    pub campaign_id: Uuid,
    /// Public handle without `@`, lowercase.
    pub handle: String,
    pub link: String,
    pub title: String,
    pub kind: CommunityKind,
    /// 0..1, from [`community_relevance`].
    pub relevance: f64,
    pub reasons: Vec<String>,
    /// Always `manual`: links come from the operator, never from scraping.
    pub source: String,
    /// The bot is a member (learned from `my_chat_member` updates).
    pub bot_member: bool,
    /// The operator confirmed the group rules allow promotional posts.
    pub allows_promotion: bool,
    /// The operator owns / administers this channel.
    pub owned: bool,
    pub created_at: DateTime<Utc>,
}

/// A parsed public Telegram link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramLink {
    pub handle: String,
    pub link: String,
}

/// Accepts `@name`, `t.me/name`, `https://t.me/name`, `https://t.me/s/name`.
/// Invite links (`t.me/+…`, `joinchat`) are refused: they are private.
pub fn parse_telegram_link(raw: &str) -> Result<TelegramLink, String> {
    let s = raw.trim();
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let handle = if let Some(h) = rest.strip_prefix('@') {
        h
    } else if let Some(p) = rest
        .strip_prefix("t.me/")
        .or_else(|| rest.strip_prefix("telegram.me/"))
    {
        if p.starts_with('+') || p.starts_with("joinchat") {
            return Err(format!(
                "`{raw}` is a private invite link; only public links are allowed"
            ));
        }
        let p = p.strip_prefix("s/").unwrap_or(p);
        p.split(['/', '?', '#']).next().unwrap_or("")
    } else {
        return Err(format!(
            "`{raw}` is not a public Telegram link (@name or t.me/name)"
        ));
    };
    let handle = handle.to_ascii_lowercase();
    if !valid_username(&handle) {
        return Err(format!("`{raw}`: invalid Telegram username"));
    }
    Ok(TelegramLink {
        link: format!("https://t.me/{handle}"),
        handle,
    })
}

/// Telegram usernames: 5..32 chars, `[a-z0-9_]`, start with a letter.
pub fn valid_username(u: &str) -> bool {
    let len = u.len();
    (5..=32).contains(&len)
        && u.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && u.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Keyword overlap of the community's title/description with the audience.
pub fn community_relevance(audience: &QualificationCriteria, text: &str) -> (f64, Vec<String>) {
    let lower = text.to_lowercase();
    let mut reasons = Vec::new();
    let mut hits = 0usize;
    let total = audience.must.len() + audience.nice.len();
    for k in audience.must.iter().chain(audience.nice.iter()) {
        if keyword_hit(&lower, k) {
            hits += 1;
            reasons.push(format!("mentions `{k}`"));
        }
    }
    for k in &audience.exclude {
        if keyword_hit(&lower, k) {
            reasons.push(format!("excluded topic `{k}`"));
            return (0.0, reasons);
        }
    }
    if total == 0 {
        return (0.0, vec!["no audience criteria".into()]);
    }
    let score = (hits as f64 / total as f64).min(1.0);
    if hits == 0 {
        reasons.push("no audience keywords in title/description".into());
    }
    (round2(score), reasons)
}

// ── criteria / qualification ─────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct QualificationCriteria {
    /// Every match adds the main weight.
    pub must: Vec<String>,
    /// Bonus signals.
    pub nice: Vec<String>,
    /// Any match disqualifies.
    pub exclude: Vec<String>,
    /// Criteria dropped because they target a sensitive category.
    #[serde(default)]
    pub rejected_sensitive: Vec<String>,
}

/// Terms that point at special categories of personal data. Criteria and
/// evidence touching them are dropped, never scored.
const SENSITIVE_TERMS: &[&str] = &[
    "здоров",
    "болезн",
    "диагноз",
    "инвалид",
    "беремен",
    "религ",
    "вера ",
    "церк",
    "мечет",
    "политич",
    "партия",
    "национальн",
    "этнич",
    "раса",
    "расов",
    "ориентац",
    "гей",
    "лгбт",
    "профсоюз",
    "судимост",
    "health",
    "disease",
    "diagnos",
    "disabilit",
    "pregnan",
    "religio",
    "church",
    "mosque",
    "politic",
    "ethnic",
    "race",
    "racial",
    "sexual orientation",
    "gay",
    "lgbt",
    "trade union",
    "criminal record",
];

pub fn is_sensitive(text: &str) -> bool {
    let lower = text.to_lowercase();
    SENSITIVE_TERMS.iter().any(|t| lower.contains(t))
}

/// Deterministic natural-language → criteria parser.
///
/// Clauses are split on `.`, `;`, `,` and newlines. A clause starting with
/// `не `/`без `/`исключ`/`not `/`no `/`exclude` is an exclusion; one with
/// `желательно`/`плюс`/`nice`/`bonus`/`prefer` is a bonus; anything else is a
/// main criterion. `ищем`/`нужны`/`looking for` prefixes are stripped.
pub fn parse_criteria(text: &str) -> QualificationCriteria {
    let mut c = QualificationCriteria::default();
    for raw in text.split(['.', ';', ',', '\n']) {
        let clause = raw.trim().to_lowercase();
        if clause.is_empty() {
            continue;
        }
        if is_sensitive(&clause) {
            c.rejected_sensitive.push(clause);
            continue;
        }
        let (bucket, body) = classify_clause(&clause);
        let body = strip_lead_words(body);
        if body.chars().count() < 2 {
            continue;
        }
        let list = match bucket {
            Bucket::Must => &mut c.must,
            Bucket::Nice => &mut c.nice,
            Bucket::Exclude => &mut c.exclude,
        };
        if !list.contains(&body) {
            list.push(body);
        }
    }
    c
}

enum Bucket {
    Must,
    Nice,
    Exclude,
}

fn classify_clause(clause: &str) -> (Bucket, &str) {
    for p in [
        "исключая ",
        "исключить ",
        "кроме ",
        "не ",
        "без ",
        "exclude ",
        "except ",
        "not ",
        "no ",
    ] {
        if let Some(rest) = clause.strip_prefix(p) {
            return (Bucket::Exclude, rest);
        }
    }
    for p in [
        "желательно ",
        "плюс ",
        "бонус ",
        "nice to have ",
        "nice ",
        "bonus ",
        "prefer ",
        "preferably ",
    ] {
        if let Some(rest) = clause.strip_prefix(p) {
            return (Bucket::Nice, rest);
        }
    }
    (Bucket::Must, clause)
}

fn strip_lead_words(s: &str) -> String {
    let mut s = s.trim();
    for p in [
        "ищем ",
        "нужны ",
        "нужен ",
        "целевая аудитория ",
        "аудитория ",
        "looking for ",
        "target ",
        "audience ",
    ] {
        if let Some(rest) = s.strip_prefix(p) {
            s = rest.trim();
        }
    }
    s.trim_matches(|c: char| c == ':' || c == '-' || c.is_whitespace())
        .to_string()
}

/// A keyword matches when every word of it (≥3 chars, first 5 letters as a
/// crude stem, so Russian inflections match) occurs in the text.
pub fn keyword_hit(lower_text: &str, keyword: &str) -> bool {
    let words: Vec<String> = keyword
        .split_whitespace()
        .filter(|w| w.chars().count() >= 3)
        .map(|w| w.chars().take(5).collect::<String>().to_lowercase())
        .collect();
    !words.is_empty() && words.iter().all(|w| lower_text.contains(w.as_str()))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LeadEvidence {
    pub criterion: String,
    pub snippet: String,
    /// Where the text was seen: a `t.me/<channel>/<id>` link or `bot_update:<id>`.
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QualificationResult {
    /// 0..100.
    pub score: u32,
    pub qualified: bool,
    pub matched_must: Vec<String>,
    pub matched_nice: Vec<String>,
    pub matched_exclude: Vec<String>,
    pub evidence: Vec<LeadEvidence>,
    pub explanation: String,
}

/// A public text attributed to a lead, with where it was seen.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PublicText {
    pub text: String,
    pub source: String,
}

/// Score threshold for `qualified`.
pub const QUALIFY_THRESHOLD: u32 = 50;

/// Scores public texts against criteria. Sensitive texts are skipped (not
/// used as evidence). Must-criteria carry 80 points, bonuses 20.
pub fn qualify(criteria: &QualificationCriteria, texts: &[PublicText]) -> QualificationResult {
    let usable: Vec<&PublicText> = texts.iter().filter(|t| !is_sensitive(&t.text)).collect();
    let skipped = texts.len() - usable.len();
    let mut evidence = Vec::new();
    let mut find = |k: &String| -> bool {
        for t in &usable {
            let lower = t.text.to_lowercase();
            if keyword_hit(&lower, k) {
                evidence.push(LeadEvidence {
                    criterion: k.clone(),
                    snippet: truncate_chars(&t.text, MAX_SNIPPET_CHARS),
                    source: t.source.clone(),
                });
                return true;
            }
        }
        false
    };
    let matched_exclude: Vec<String> = criteria
        .exclude
        .iter()
        .filter(|k| find(k))
        .cloned()
        .collect();
    let matched_must: Vec<String> = criteria.must.iter().filter(|k| find(k)).cloned().collect();
    let matched_nice: Vec<String> = criteria.nice.iter().filter(|k| find(k)).cloned().collect();
    let must_part = if criteria.must.is_empty() {
        0.0
    } else {
        80.0 * matched_must.len() as f64 / criteria.must.len() as f64
    };
    let nice_part = if criteria.nice.is_empty() {
        0.0
    } else {
        20.0 * matched_nice.len() as f64 / criteria.nice.len() as f64
    };
    let mut score = (must_part + nice_part).round() as u32;
    if !matched_exclude.is_empty() {
        score = 0;
    }
    let qualified = score >= QUALIFY_THRESHOLD && matched_exclude.is_empty();
    let mut parts = vec![format!(
        "must {}/{}, nice {}/{}",
        matched_must.len(),
        criteria.must.len(),
        matched_nice.len(),
        criteria.nice.len()
    )];
    if !matched_exclude.is_empty() {
        parts.push(format!("excluded by: {}", matched_exclude.join(", ")));
    }
    if usable.is_empty() {
        parts.push("no public texts to analyse".into());
    }
    if skipped > 0 {
        parts.push(format!("{skipped} text(s) skipped: sensitive category"));
    }
    parts.push(if qualified {
        "qualified".into()
    } else {
        format!("below threshold {QUALIFY_THRESHOLD}")
    });
    QualificationResult {
        score,
        qualified,
        matched_must,
        matched_nice,
        matched_exclude,
        evidence,
        explanation: parts.join("; "),
    }
}

// ── leads ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum OutreachStage {
    Discovered,
    Qualified,
    Contacted,
    Replied,
    Interested,
    Converted,
    Rejected,
}

impl OutreachStage {
    pub const ALL: [Self; 7] = [
        Self::Discovered,
        Self::Qualified,
        Self::Contacted,
        Self::Replied,
        Self::Interested,
        Self::Converted,
        Self::Rejected,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discovered => "discovered",
            Self::Qualified => "qualified",
            Self::Contacted => "contacted",
            Self::Replied => "replied",
            Self::Interested => "interested",
            Self::Converted => "converted",
            Self::Rejected => "rejected",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|x| x.as_str() == s)
    }

    fn rank(self) -> u8 {
        match self {
            Self::Discovered => 0,
            Self::Qualified => 1,
            Self::Contacted => 2,
            Self::Replied => 3,
            Self::Interested => 4,
            Self::Converted => 5,
            Self::Rejected => 6,
        }
    }

    /// Forward moves (skips allowed: an inbound lead may jump straight to
    /// `replied`), any stage → `rejected`, and `rejected` → `qualified` for a
    /// manual reopen. `converted` is final.
    pub fn can_move_to(self, to: Self) -> bool {
        if self == to {
            return true;
        }
        match (self, to) {
            (Self::Converted, _) => false,
            (_, Self::Rejected) => true,
            (Self::Rejected, Self::Qualified) => true,
            (Self::Rejected, _) => false,
            (a, b) => b.rank() > a.rank(),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConsentStatus {
    /// Seen publicly; no contact permission.
    Unknown,
    /// The person wrote to the bot first (`/start`, a message).
    Inbound,
    /// Explicit yes recorded by the operator.
    OptedIn,
    /// Asked to stop; never contact again.
    OptedOut,
}

impl ConsentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Inbound => "inbound",
            Self::OptedIn => "opted_in",
            Self::OptedOut => "opted_out",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "unknown" => Some(Self::Unknown),
            "inbound" => Some(Self::Inbound),
            "opted_in" => Some(Self::OptedIn),
            "opted_out" => Some(Self::OptedOut),
            _ => None,
        }
    }
    /// A personal message is allowed only after the person reached out or
    /// opted in. A public username alone never allows it.
    pub fn allows_dm(self) -> bool {
        matches!(self, Self::Inbound | Self::OptedIn)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OutreachLead {
    pub id: Uuid,
    pub campaign_id: Uuid,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Numeric Telegram user id: only stored when the user contacted the bot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telegram_user_id: Option<i64>,
    /// Private chat with the bot (exists only after inbound contact).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_chat_id: Option<i64>,
    /// `manual`, `public_post`, `bot_inbound`, `deep_link`.
    pub source: String,
    pub source_link: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub community_id: Option<Uuid>,
    pub fit_signals: Vec<String>,
    pub score: u32,
    pub explanation: String,
    pub evidence: Vec<LeadEvidence>,
    pub stage: OutreachStage,
    pub consent: ConsentStatus,
    /// Free-form restrictions (`no_dm`, `group_only`, …).
    pub restrictions: Vec<String>,
    pub dedupe_key: String,
    pub messages_sent: u32,
    pub unanswered: u32,
    /// First time the score crossed [`QUALIFY_THRESHOLD`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualified_at: Option<DateTime<Utc>>,
    /// First reply after an outbound message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replied_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crm_lead_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One dedupe key per person: Telegram id beats username beats link.
pub fn lead_dedupe_key(
    campaign_id: Uuid,
    telegram_user_id: Option<i64>,
    username: Option<&str>,
    source_link: &str,
) -> String {
    if let Some(id) = telegram_user_id {
        return format!("{campaign_id}:tg:{id}");
    }
    if let Some(u) = username.map(normalize_username).filter(|u| !u.is_empty()) {
        return format!("{campaign_id}:u:{u}");
    }
    format!("{campaign_id}:l:{}", source_link.trim().to_lowercase())
}

pub fn normalize_username(u: &str) -> String {
    u.trim().trim_start_matches('@').to_ascii_lowercase()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LeadEvent {
    pub id: Uuid,
    pub lead_id: Uuid,
    /// `created`, `updated`, `qualified`, `stage`, `message_out`,
    /// `message_in`, `consent`, `corrected`.
    pub kind: String,
    pub detail: Value,
    pub actor: String,
    pub at: DateTime<Utc>,
}

// ── replies ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutreachReplyClass {
    OptOut,
    Interested,
    NotInterested,
    Question,
    Neutral,
}

impl OutreachReplyClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OptOut => "opt_out",
            Self::Interested => "interested",
            Self::NotInterested => "not_interested",
            Self::Question => "question",
            Self::Neutral => "neutral",
        }
    }
    /// Stage the reply moves the lead to.
    pub fn stage(self) -> OutreachStage {
        match self {
            Self::OptOut | Self::NotInterested => OutreachStage::Rejected,
            Self::Interested => OutreachStage::Interested,
            Self::Question | Self::Neutral => OutreachStage::Replied,
        }
    }
}

/// Rule-based classifier. Opt-out wins over everything else.
pub fn classify_outreach_reply(text: &str) -> OutreachReplyClass {
    let t = text.trim().to_lowercase();
    let has = |xs: &[&str]| xs.iter().any(|x| t.contains(x));
    if t == "stop"
        || t == "/stop"
        || has(&[
            "стоп",
            "отпиш",
            "не пишите",
            "больше не пиш",
            "unsubscribe",
            "stop messaging",
            "don't message",
            "do not message",
            "спам",
        ])
    {
        return OutreachReplyClass::OptOut;
    }
    if has(&[
        "не интерес",
        "не нужно",
        "не надо",
        "неактуал",
        "no thanks",
        "not interested",
        "no, thanks",
    ]) {
        return OutreachReplyClass::NotInterested;
    }
    if has(&[
        "интерес",
        "давайте",
        "хочу",
        "запиш",
        "демо",
        "попроб",
        "созвон",
        "interested",
        "let's",
        "sign me up",
        "demo",
        "trial",
        "sounds good",
    ]) {
        return OutreachReplyClass::Interested;
    }
    if t.contains('?') || has(&["сколько", "как ", "какая цена", "how ", "what ", "price"])
    {
        return OutreachReplyClass::Question;
    }
    OutreachReplyClass::Neutral
}

// ── drafts / sending ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SendChannel {
    /// Bot → private chat of a user who started the bot.
    BotDm,
    /// Bot → a public group where it is a member and promotion is allowed.
    GroupReply,
    /// Bot → a channel the operator owns (announcement).
    ChannelPost,
}

impl SendChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BotDm => "bot_dm",
            Self::GroupReply => "group_reply",
            Self::ChannelPost => "channel_post",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "bot_dm" | "dm" => Some(Self::BotDm),
            "group_reply" | "group" => Some(Self::GroupReply),
            "channel_post" | "channel" | "announcement" => Some(Self::ChannelPost),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DraftStatus {
    Draft,
    Approved,
    Rejected,
    /// Claimed by a sender; a draft stuck here was interrupted mid-send and
    /// is never resent automatically (the message may have been delivered).
    Sending,
    Sent,
    Failed,
}

impl DraftStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Sending => "sending",
            Self::Sent => "sent",
            Self::Failed => "failed",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "draft" => Some(Self::Draft),
            "approved" => Some(Self::Approved),
            "rejected" => Some(Self::Rejected),
            "sending" => Some(Self::Sending),
            "sent" => Some(Self::Sent),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct OutreachDraft {
    pub id: Uuid,
    pub campaign_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub community_id: Option<Uuid>,
    pub channel: SendChannel,
    pub connection_id: Uuid,
    /// Target chat (private chat id, group id or `@channel`).
    pub chat: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<i64>,
    pub text: String,
    /// Why this message, what it is based on.
    pub rationale: String,
    pub status: DraftStatus,
    pub created_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_message_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Deep link that starts a private chat with the bot. The payload is limited
/// by Telegram to 64 chars of `[A-Za-z0-9_-]`.
pub fn bot_deep_link(bot_username: &str, payload: &str) -> Result<String, String> {
    if payload.is_empty()
        || payload.len() > 64
        || !payload
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err("deep link payload must be 1..64 chars of [A-Za-z0-9_-]".into());
    }
    let bot = normalize_username(bot_username);
    if !valid_username(&bot) {
        return Err("invalid bot username".into());
    }
    Ok(format!("https://t.me/{bot}?start={payload}"))
}

// ── metrics ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct OutreachMetrics {
    pub communities: u64,
    pub found: u64,
    /// Leads that wrote to the bot first.
    pub inbound: u64,
    pub qualified: u64,
    pub contacted: u64,
    pub replies: u64,
    pub interested: u64,
    pub converted: u64,
    pub rejected: u64,
    pub opt_outs: u64,
    pub drafts_pending: u64,
    pub messages_sent: u64,
    pub errors: u64,
    pub spend: f64,
    /// `spend / converted`; `None` until something converts.
    pub cac: Option<f64>,
    pub reply_rate: f64,
}

impl OutreachMetrics {
    pub fn finish(mut self) -> Self {
        self.cac = (self.converted > 0).then(|| round2(self.spend / self.converted as f64));
        self.reply_rate = if self.contacted > 0 {
            round2(self.replies as f64 / self.contacted as f64)
        } else {
            0.0
        };
        self
    }
}

pub fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_public_links_only() {
        assert_eq!(
            parse_telegram_link("@SaaS_Founders").unwrap().handle,
            "saas_founders"
        );
        assert_eq!(
            parse_telegram_link("https://t.me/s/saas_founders/123")
                .unwrap()
                .link,
            "https://t.me/saas_founders"
        );
        assert!(parse_telegram_link("https://t.me/+AbCdEf").is_err());
        assert!(parse_telegram_link("https://t.me/joinchat/xyz").is_err());
        assert!(parse_telegram_link("https://example.com/x").is_err());
        assert!(parse_telegram_link("@abc").is_err());
    }

    #[test]
    fn criteria_from_text_drop_sensitive_clauses() {
        let c = parse_criteria(
            "Ищем основателей SaaS стартапов, CRM для малого бизнеса. \
             Желательно B2B продажи; не крипта; религиозные взгляды",
        );
        assert_eq!(
            c.must,
            vec!["основателей saas стартапов", "crm для малого бизнеса"]
        );
        assert_eq!(c.nice, vec!["b2b продажи"]);
        assert_eq!(c.exclude, vec!["крипта"]);
        assert_eq!(c.rejected_sensitive.len(), 1);
    }

    #[test]
    fn qualification_scores_with_evidence_and_skips_sensitive() {
        let c = parse_criteria("saas, crm. желательно b2b. не крипта");
        let texts = vec![
            PublicText {
                text: "Запускаем SaaS, ищем CRM для команды".into(),
                source: "https://t.me/x/1".into(),
            },
            PublicText {
                text: "Моё здоровье важнее, CRM и b2b".into(),
                source: "https://t.me/x/2".into(),
            },
        ];
        let r = qualify(&c, &texts);
        assert_eq!(r.matched_must, vec!["saas", "crm"]);
        assert!(
            r.matched_nice.is_empty(),
            "b2b is only in the sensitive text"
        );
        assert_eq!(r.score, 80);
        assert!(r.qualified);
        assert!(r.evidence.iter().all(|e| e.source == "https://t.me/x/1"));
        assert!(r.explanation.contains("sensitive"));

        let bad = qualify(
            &c,
            &[PublicText {
                text: "saas crm крипта".into(),
                source: "s".into(),
            }],
        );
        assert_eq!(bad.score, 0);
        assert!(!bad.qualified);
    }

    #[test]
    fn stage_graph() {
        use OutreachStage::*;
        assert!(Discovered.can_move_to(Qualified));
        assert!(Discovered.can_move_to(Replied));
        assert!(!Contacted.can_move_to(Qualified));
        assert!(Interested.can_move_to(Rejected));
        assert!(Rejected.can_move_to(Qualified));
        assert!(!Rejected.can_move_to(Converted));
        assert!(!Converted.can_move_to(Rejected));
    }

    #[test]
    fn username_is_not_consent() {
        assert!(!ConsentStatus::Unknown.allows_dm());
        assert!(!ConsentStatus::OptedOut.allows_dm());
        assert!(ConsentStatus::Inbound.allows_dm());
    }

    #[test]
    fn replies_are_classified_opt_out_first() {
        assert_eq!(
            classify_outreach_reply("Стоп, интересно но не пишите"),
            OutreachReplyClass::OptOut
        );
        assert_eq!(classify_outreach_reply("STOP"), OutreachReplyClass::OptOut);
        assert_eq!(
            classify_outreach_reply("Интересно, давайте демо"),
            OutreachReplyClass::Interested
        );
        assert_eq!(
            classify_outreach_reply("Не интересно"),
            OutreachReplyClass::NotInterested
        );
        assert_eq!(
            classify_outreach_reply("Сколько стоит?"),
            OutreachReplyClass::Question
        );
        assert_eq!(classify_outreach_reply("ок"), OutreachReplyClass::Neutral);
    }

    #[test]
    fn dedupe_prefers_stable_ids() {
        let c = Uuid::nil();
        assert_eq!(
            lead_dedupe_key(c, Some(5), Some("x"), "l"),
            format!("{c}:tg:5")
        );
        assert_eq!(
            lead_dedupe_key(c, None, Some("@Bob_Name"), "l"),
            format!("{c}:u:bob_name")
        );
    }

    #[test]
    fn deep_link_payload_is_validated() {
        assert_eq!(
            bot_deep_link("@my_saas_bot", "c1_demo").unwrap(),
            "https://t.me/my_saas_bot?start=c1_demo"
        );
        assert!(bot_deep_link("my_saas_bot", "has space").is_err());
    }

    #[test]
    fn metrics_cac() {
        let m = OutreachMetrics {
            converted: 2,
            spend: 30.0,
            contacted: 4,
            replies: 3,
            ..Default::default()
        }
        .finish();
        assert_eq!(m.cac, Some(15.0));
        assert_eq!(m.reply_rate, 0.75);
        assert_eq!(OutreachMetrics::default().finish().cac, None);
    }
}

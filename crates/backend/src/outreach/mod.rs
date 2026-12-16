//! Telegram outreach engine: Bot API connector, lawful discovery, leads,
//! qualification, approved sending and the CRM hand-off.
//!
//! Data types and the pure rules live in `boarddo_shared::v2::outreach`;
//! persistence in `storage/outreach.rs`.

pub mod bot_api;
pub mod campaigns;
pub mod drafts;
pub mod inbound;
pub mod leads;
pub mod service;
pub mod tools;

#[cfg(test)]
mod tests;

//! The single outbound assembly path.
//!
//! Every outbound message — replies from a [`crate::weixin_agent::MessageContext`], direct sends
//! from a [`crate::weixin_agent::WeixinClient`], and tool-call progress from an
//! [`OutboundRun`] — is assembled here, so protocol fields such as `run_id` are
//! threaded through exactly one place.
//!
//! Request construction itself lives in [`crate::weixin_agent::messaging::send`]; this module
//! only decides *what* to send and applies configured policy (the markdown
//! filter). It never builds requests inline.

use std::path::Path;
use std::sync::Arc;

use crate::weixin_agent::api::client::HttpApiClient;
use crate::weixin_agent::api::config_cache::ConfigCache;
use crate::weixin_agent::error::Result;
use crate::weixin_agent::messaging::inbound::SendResult;
use crate::weixin_agent::messaging::outbound_run::OutboundRun;
use crate::weixin_agent::types::{MessageItem, TypingStatus};

/// Outbound sender shared by the client, message contexts, and outbound runs.
pub struct MessageSender {
    pub(crate) api: Arc<HttpApiClient>,
    pub(crate) cdn_base_url: String,
    pub(crate) config_cache: Arc<ConfigCache>,
    pub(crate) markdown_filter_enabled: bool,
}

impl MessageSender {
    /// Send text with an optional run ID. Applies the markdown filter per config.
    pub(crate) async fn send_text(
        &self,
        to: &str,
        text: &str,
        context_token: Option<&str>,
        run_id: Option<&str>,
    ) -> Result<SendResult> {
        crate::weixin_agent::messaging::send::send_text(
            &self.api,
            to,
            text,
            context_token,
            run_id,
            self.markdown_filter_enabled,
            self.api.base_info(),
        )
        .await
    }

    /// Upload and send a media file with an optional run ID.
    pub(crate) async fn send_media(
        &self,
        to: &str,
        file_path: &Path,
        context_token: Option<&str>,
        run_id: Option<&str>,
    ) -> Result<SendResult> {
        crate::weixin_agent::messaging::send_media::send_media_file(
            &self.api,
            &self.cdn_base_url,
            to,
            file_path,
            "",
            context_token,
            run_id,
            self.api.base_info(),
        )
        .await
    }

    /// Send exactly one pre-built message item with an optional run ID.
    pub(crate) async fn send_item(
        &self,
        to: &str,
        item: MessageItem,
        context_token: Option<&str>,
        run_id: Option<&str>,
    ) -> Result<SendResult> {
        let req = crate::weixin_agent::messaging::send::build_item_message(
            to,
            item,
            context_token,
            run_id,
            self.api.base_info(),
        );
        let message_id = req.msg.client_id.clone().unwrap_or_default();
        self.api.send_message(&req).await?;
        Ok(SendResult { message_id })
    }

    /// Set the typing indicator for a user — the single implementation shared
    /// by [`crate::weixin_agent::MessageContext`] and [`crate::weixin_agent::WeixinClient`]. The ticket is
    /// fetched/cached internally per user (24h TTL + jitter + backoff).
    pub(crate) async fn set_typing(
        &self,
        to: &str,
        context_token: Option<&str>,
        status: TypingStatus,
    ) -> Result<()> {
        let ticket = self.config_cache.get_typing_ticket(to, context_token).await;
        let req =
            crate::weixin_agent::messaging::send::build_typing_request(to, ticket, status, self.api.base_info());
        self.api.send_typing(&req).await
    }

    /// Start an outbound run with an auto-generated run ID.
    pub(crate) fn run(self: &Arc<Self>, to: &str, context_token: Option<&str>) -> OutboundRun {
        OutboundRun::new(Arc::clone(self), to, context_token)
    }
}

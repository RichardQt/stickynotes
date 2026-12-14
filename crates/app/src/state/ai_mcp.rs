//! AI model testing, in-note selected text expansion, and the built-in local
//! MCP server with WebDAV auto-sync conflict protection.

use super::{
    debug_log, get_theme, short_id, AiExpandPopover, AiExpandStatus, AiTestState, AppState,
    McpServerStatus, SettingsPage, SyncPass, SyncStatus,
};
use futures::channel::mpsc::unbounded;
use futures::StreamExt as _;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::*;
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use stickynotes_core::{
    ai::{self, ExpandMode, ExpandRequest},
    config,
    mcp::{self, McpToolCall, McpToolResult},
    store,
};

/// How long after the last MCP write automated WebDAV pulls/uploads wait, so a
/// multi-step external agent session is never interrupted mid-edit.
const MCP_SYNC_COOLDOWN: Duration = Duration::from_secs(10);

enum AiStreamEvent {
    Delta(String),
    Done(Result<String, String>),
}

impl AppState {
    // =========================================================================
    // AI settings & model availability test
    // =========================================================================

    /// Probe the configured custom OpenAI-compatible model with a real minimal
    /// `chat/completions` request and report latency or exact API error inline.
    pub fn test_ai_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ai_test == AiTestState::Testing {
            return;
        }
        let _ = self.persist_settings(cx);
        let cfg = self.config.ai.clone();
        self.ai_test = AiTestState::Testing;
        cx.notify();

        let this = cx.weak_entity();
        window
            .spawn(cx, async move |cx: &mut AsyncWindowContext| {
                let result = cx
                    .background_executor()
                    .spawn(async move { ai::test_model(&cfg) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.ai_test = match result {
                        Ok(ok) => AiTestState::Ok(format!(
                            "模型 {} 可用 · {} ms",
                            ok.model, ok.latency_ms
                        )),
                        Err(msg) => AiTestState::Err(msg),
                    };
                    cx.notify();
                });
            })
            .detach();
    }

    /// Open the settings dialog straight onto the AI page (used when clicking
    /// "前往 AI 设置" from the unconfigured expansion popover).
    pub fn open_ai_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ai_menu_open = false;
        self.close_ai_expand_popover(false, window, cx);
        self.open_settings(window, cx);
        self.set_settings_page(SettingsPage::Ai, window, cx);
    }

    // =========================================================================
    // Local MCP server lifecycle & settings
    // =========================================================================

    /// Start, restart, or stop the built-in loopback MCP server to match
    /// `self.config.mcp`.
    pub fn sync_mcp_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_mcp_server();

        if self.startup_error.is_some() || !self.config.mcp.enabled {
            self.mcp_status = McpServerStatus::Stopped;
            cx.notify();
            return;
        }

        let cfg = self.config.mcp.clone();
        let (tx, mut rx) = unbounded::<(McpToolCall, std::sync::mpsc::SyncSender<McpToolResult>)>();

        match mcp::start_server(cfg, move |call| {
            let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
            if tx.unbounded_send((call, reply_tx)).is_err() {
                return McpToolResult::err("便签应用正在关闭，暂时无法处理请求");
            }
            reply_rx
                .recv_timeout(Duration::from_secs(15))
                .unwrap_or_else(|_| McpToolResult::err("处理 MCP 请求超时"))
        }) {
            Ok(handle) => {
                let endpoint = handle.endpoint_url();
                debug_log(&format!("mcp server started endpoint={endpoint}"));
                self.mcp_server = Some(handle);
                self.mcp_status = McpServerStatus::Running { endpoint };

                let this = cx.weak_entity();
                window
                    .spawn(cx, async move |cx: &mut AsyncWindowContext| {
                        while let Some((call, reply_tx)) = rx.next().await {
                            let res = this.update_in(cx, |this, window, cx| {
                                this.handle_mcp_tool_call(call, window, cx)
                            });
                            match res {
                                Ok(result) => {
                                    let _ = reply_tx.send(result);
                                }
                                Err(_) => break,
                            }
                        }
                    })
                    .detach();
            }
            Err(err) => {
                debug_log(&format!("mcp server failed: {err}"));
                self.mcp_status = McpServerStatus::Error(err);
            }
        }
        cx.notify();
    }

    pub fn stop_mcp_server(&mut self) {
        if let Some(handle) = self.mcp_server.take() {
            handle.stop();
            debug_log("mcp server stopped");
        }
    }

    pub fn set_mcp_enabled(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.config.mcp.enabled == enabled {
            return;
        }
        let _ = self.persist_settings(cx);
        // Generate a bearer token automatically the first time MCP is enabled
        // with an empty token, giving loopback clients safe-by-default auth.
        if enabled && self.config.mcp.token.trim().is_empty() {
            let token = config::generate_mcp_token();
            self.config.mcp.token = token.clone();
            if let Some(s) = &self.settings {
                s.mcp_token.update(cx, |input, cx| input.set_value(token, window, cx));
            }
        }
        self.config.mcp.enabled = enabled;
        if let Err(e) = self.config.save() {
            self.status = SyncStatus::Error(format!("保存设置失败：{e}"));
        }
        self.sync_mcp_server(window, cx);
    }

    pub fn set_mcp_allow_delete(
        &mut self,
        allow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.config.mcp.allow_delete == allow {
            return;
        }
        self.config.mcp.allow_delete = allow;
        if let Err(e) = self.config.save() {
            self.status = SyncStatus::Error(format!("保存设置失败：{e}"));
        }
        if self.config.mcp.enabled {
            self.sync_mcp_server(window, cx);
        } else {
            cx.notify();
        }
    }

    pub fn regenerate_mcp_token(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let token = config::generate_mcp_token();
        self.config.mcp.token = token.clone();
        if let Some(s) = &self.settings {
            s.mcp_token
                .update(cx, |input, cx| input.set_value(token, window, cx));
        }
        if let Err(e) = self.config.save() {
            self.status = SyncStatus::Error(format!("保存设置失败：{e}"));
        }
        if self.config.mcp.enabled {
            self.sync_mcp_server(window, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn on_mcp_port_typed(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mcp_port_epoch = self.mcp_port_epoch.wrapping_add(1);
        match config::parse_mcp_port(text) {
            Ok(port) => {
                self.mcp_port_error = None;
                if self.config.mcp.port != port {
                    self.config.mcp.port = port;
                    if let Err(e) = self.config.save() {
                        self.status = SyncStatus::Error(format!("保存设置失败：{e}"));
                    }
                    if self.config.mcp.enabled {
                        self.sync_mcp_server(window, cx);
                    }
                }
                cx.notify();
            }
            Err(error) => {
                let epoch = self.mcp_port_epoch;
                let this = cx.weak_entity();
                window
                    .spawn(cx, async move |cx: &mut AsyncWindowContext| {
                        cx.background_executor()
                            .timer(Duration::from_millis(600))
                            .await;
                        let _ = this.update(cx, |this, cx| {
                            if this.mcp_port_epoch == epoch {
                                this.mcp_port_error = Some(error);
                                cx.notify();
                            }
                        });
                    })
                    .detach();
            }
        }
    }

    pub fn copy_mcp_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.persist_settings(cx);
        let snippet = self.config.mcp.client_config_json();
        cx.write_to_clipboard(ClipboardItem::new_string(snippet));
        self.mcp_copied = true;
        self.mcp_copied_epoch = self.mcp_copied_epoch.wrapping_add(1);
        let epoch = self.mcp_copied_epoch;
        cx.notify();
        let this = cx.weak_entity();
        window
            .spawn(cx, async move |cx: &mut AsyncWindowContext| {
                cx.background_executor()
                    .timer(Duration::from_millis(1800))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.mcp_copied_epoch == epoch {
                        this.mcp_copied = false;
                        cx.notify();
                    }
                });
            })
            .detach();
    }

    // =========================================================================
    // MCP <-> WebDAV conflict protection
    // =========================================================================

    /// True while external MCP write edits are within their active cooldown
    /// window; automatic WebDAV pulls and uploads wait until this settles.
    pub(super) fn is_mcp_edit_cooling(&self) -> bool {
        self.mcp_active_until
            .is_some_and(|until| Instant::now() < until)
    }

    /// True if `id` must not be deleted or overwritten by a WebDAV pass that
    /// started at `pass_mcp_seq`.
    pub(super) fn is_mcp_protected(&self, id: &str, pass_mcp_seq: u64) -> bool {
        self.mcp_protected_ids
            .get(id)
            .is_some_and(|&seq| seq > pass_mcp_seq || self.is_mcp_edit_cooling())
    }

    /// Prune protected ids that have been safely uploaded by a completed pass.
    pub(super) fn prune_mcp_protections(&mut self, pass_mcp_seq: u64) {
        if self.is_mcp_edit_cooling() {
            return;
        }
        self.mcp_protected_ids.retain(|_, seq| *seq > pass_mcp_seq);
    }

    /// Mark an MCP mutation so in-flight WebDAV passes cannot clobber or delete
    /// the affected note, and defer automatic WebDAV sync until editing settles.
    fn record_mcp_write(&mut self, note_id: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        self.mcp_write_seq = self.mcp_write_seq.wrapping_add(1);
        let seq = self.mcp_write_seq;
        if let Some(id) = note_id {
            self.mcp_protected_ids.insert(id.to_string(), seq);
        }
        self.mcp_active_until = Some(Instant::now() + MCP_SYNC_COOLDOWN);

        if !self.config.webdav_auto || !self.config.webdav_configured() {
            return;
        }

        // Cancel any earlier shorter debounce so WebDAV waits until the full
        // MCP cooldown completes after the last agent edit.
        self.webdav_epoch = self.webdav_epoch.wrapping_add(1);
        let epoch = self.webdav_epoch;
        let delay = MCP_SYNC_COOLDOWN.max(self.config.sync_delay());
        let this = cx.weak_entity();
        window
            .spawn(cx, async move |cx: &mut AsyncWindowContext| {
                cx.background_executor().timer(delay).await;
                let _ = this.update_in(cx, |this, window, cx| {
                    if this.webdav_epoch == epoch && !this.is_mcp_edit_cooling() {
                        this.start_webdav_sync(window, cx, SyncPass::Visible);
                    }
                });
            })
            .detach();
    }

    // =========================================================================
    // MCP tool execution on the UI thread (single writer)
    // =========================================================================

    fn handle_mcp_tool_call(
        &mut self,
        call: McpToolCall,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> McpToolResult {
        if self.startup_error.is_some() {
            return McpToolResult::err("便签数据库未打开，无法执行操作");
        }

        match call {
            McpToolCall::ListNotes { query, tag, limit } => {
                self.flush_pending_save(cx);
                let notes = match self.store.live_notes() {
                    Ok(n) => n,
                    Err(e) => return McpToolResult::err(format!("读取便签失败：{e}")),
                };
                let q_lower = query.as_deref().map(str::to_lowercase);
                let tag_lower = tag.as_deref().map(str::to_lowercase);

                let mut items = Vec::new();
                for note in notes {
                    let note_tags: Vec<String> = self
                        .tags_for_note(&note.id)
                        .iter()
                        .map(|t| t.name.clone())
                        .collect();
                    if let Some(ref want_tag) = tag_lower {
                        if !note_tags.iter().any(|t| t.to_lowercase() == *want_tag) {
                            continue;
                        }
                    }
                    if let Some(ref q) = q_lower {
                        let searchable = store::search_text(&note.markdown).to_lowercase();
                        if !searchable.contains(q) {
                            continue;
                        }
                    }
                    let (title, snippet) = store::title_and_snippet(&note.markdown);
                    items.push(json!({
                        "id": note.id,
                        "title": title,
                        "snippet": snippet,
                        "theme": note.theme,
                        "tags": note_tags,
                        "pinned": self.is_pinned(&note.id),
                        "updated_at": note.updated_at,
                    }));
                    if items.len() >= limit {
                        break;
                    }
                }
                McpToolResult::ok_json(&json!({
                    "count": items.len(),
                    "notes": items
                }))
            }
            McpToolCall::GetNote { id, include_images } => {
                if self.selected_id.as_deref() == Some(id.as_str()) {
                    self.flush_pending_save(cx);
                }
                let notes = match self.store.live_notes() {
                    Ok(n) => n,
                    Err(e) => return McpToolResult::err(format!("读取便签失败：{e}")),
                };
                let Some(note) = notes.into_iter().find(|n| n.id == id) else {
                    return McpToolResult::err(format!("未找到便签：{id}"));
                };
                let (title, _) = store::title_and_snippet(&note.markdown);
                let markdown = if include_images {
                    note.markdown
                } else {
                    store::strip_embedded_pictures(&note.markdown).into_owned()
                };
                let tags: Vec<String> = self
                    .tags_for_note(&note.id)
                    .iter()
                    .map(|t| t.name.clone())
                    .collect();
                McpToolResult::ok_json(&json!({
                    "id": note.id,
                    "title": title,
                    "markdown": markdown,
                    "theme": note.theme,
                    "tags": tags,
                    "pinned": self.is_pinned(&note.id),
                    "created_at": note.created_at,
                    "updated_at": note.updated_at,
                }))
            }
            McpToolCall::CreateNote {
                markdown,
                theme,
                tags,
                pinned,
            } => {
                let theme_name = theme
                    .as_deref()
                    .map(|t| get_theme(t).name)
                    .unwrap_or("White");
                let id = match self.store.create_note(&markdown, theme_name) {
                    Ok(id) => id,
                    Err(e) => return McpToolResult::err(format!("新建便签失败：{e}")),
                };
                for tag_name in &tags {
                    if let Ok(tid) = self.store.create_tag(tag_name) {
                        let _ = self.store.tag_note(&id, tid);
                    }
                }
                if pinned {
                    let _ = self.store.set_pinned(&id, true);
                }
                self.record_mcp_write(Some(&id), window, cx);
                self.search_index_put(&id, &markdown);
                if let Ok(list) = self.store.list_notes() {
                    self.notes = list;
                }
                self.reload_tags_cache();
                if self.selected_id.is_none() {
                    self.select_note(&id, window, cx);
                }
                self.status = SyncStatus::Saved("MCP 已新建便签".into());
                debug_log(&format!("mcp create_note id={}", short_id(&id)));
                cx.notify();
                McpToolResult::ok_json(&json!({
                    "id": id,
                    "theme": theme_name,
                    "tags": tags,
                    "pinned": pinned
                }))
            }
            McpToolCall::UpdateNote {
                id,
                markdown,
                append,
                theme,
                tags,
                pinned,
            } => {
                let existing = match self.store.note_markdown(&id) {
                    Ok(Some(md)) => md,
                    Ok(None) => return McpToolResult::err(format!("未找到便签：{id}")),
                    Err(e) => return McpToolResult::err(format!("读取便签失败：{e}")),
                };

                // Cancel any pending local editor debounce for this note so an
                // older buffer cannot overwrite the MCP edit moments later.
                let is_open = self.selected_id.as_deref() == Some(id.as_str());
                if is_open {
                    self.save_epoch = self.save_epoch.wrapping_add(1);
                    if self
                        .pending_save
                        .as_ref()
                        .is_some_and(|(pid, _)| pid == &id)
                    {
                        self.pending_save = None;
                    }
                    if self
                        .ai_expand
                        .as_ref()
                        .is_some_and(|p| p.note_id == id)
                    {
                        if let Some(ed) = &self.editor {
                            ed.update(cx, |ed, _| ed.invalidate_captures());
                        }
                    }
                }
                if markdown.is_some() && self.quick_note_id() == Some(id.as_str()) {
                    self.quick_close(cx);
                }

                let mut final_md = existing.clone();
                if let Some(new_md) = markdown {
                    final_md = if append {
                        if existing.trim().is_empty() {
                            new_md
                        } else if new_md.trim().is_empty() {
                            existing
                        } else {
                            format!("{}\n\n{}", existing.trim_end(), new_md)
                        }
                    } else {
                        new_md
                    };
                    if let Err(e) = self.store.save_markdown(&id, &final_md) {
                        return McpToolResult::err(format!("更新便签内容失败：{e}"));
                    }
                    self.search_index_put(&id, &final_md);
                }
                if let Some(theme_raw) = theme {
                    let theme_name = get_theme(&theme_raw).name;
                    if let Err(e) = self.store.set_theme(&id, theme_name) {
                        return McpToolResult::err(format!("更新便签颜色失败：{e}"));
                    }
                }
                if let Some(new_tags) = tags {
                    let old_tags: Vec<i64> = self
                        .tags_for_note(&id)
                        .iter()
                        .map(|t| t.id)
                        .collect();
                    for tid in old_tags {
                        let _ = self.store.untag_note(&id, tid);
                    }
                    for name in &new_tags {
                        if let Ok(tid) = self.store.create_tag(name) {
                            let _ = self.store.tag_note(&id, tid);
                        }
                    }
                }
                if let Some(pin) = pinned {
                    if let Err(e) = self.store.set_pinned(&id, pin) {
                        return McpToolResult::err(format!("更新置顶状态失败：{e}"));
                    }
                }

                self.record_mcp_write(Some(&id), window, cx);
                if let Ok(list) = self.store.list_notes() {
                    self.notes = list;
                }
                self.reload_tags_cache();
                if is_open {
                    // Re-load the open note so title, body editor, and
                    // `last_saved_md` match what MCP wrote.
                    self.last_saved_md = Some(final_md);
                    self.select_note(&id, window, cx);
                }
                self.status = SyncStatus::Saved("MCP 已更新便签".into());
                debug_log(&format!("mcp update_note id={}", short_id(&id)));
                cx.notify();
                McpToolResult::ok_json(&json!({ "id": id, "updated": true }))
            }
            McpToolCall::DeleteNote { id } => {
                if !self.config.mcp.allow_delete {
                    return McpToolResult::err("已在「设置 › AI」中禁止外部 Agent 删除便签");
                }
                match self.store.note_markdown(&id) {
                    Ok(Some(_)) => {}
                    Ok(None) => return McpToolResult::err(format!("未找到便签：{id}")),
                    Err(e) => return McpToolResult::err(format!("读取便签失败：{e}")),
                }
                // `delete_note_by_id` soft-deletes, records & saves `webdav_deletions`,
                // clears open selection / quick note, and reloads UI. We then
                // call `record_mcp_write` to override its short debounce with
                // the safer MCP cooldown window.
                self.delete_note_by_id(&id, window, cx);
                self.record_mcp_write(None, window, cx);
                self.status = SyncStatus::Saved("MCP 已删除便签".into());
                debug_log(&format!("mcp delete_note id={}", short_id(&id)));
                cx.notify();
                McpToolResult::ok_json(&json!({ "id": id, "deleted": true }))
            }
        }
    }

    // =========================================================================
    // In-note right-click AI context palette & expansion popover
    // =========================================================================

    pub fn open_ai_context_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.editor.is_none() || self.selected_id.is_none() {
            return;
        }
        self.md_tip = None;
        self.md_tip_closed_at = None;
        self.editor_popover = None;
        if self.link_popover_open {
            self.close_link_popover(false, window, cx);
        }
        if self.ai_expand_open {
            self.close_ai_expand_popover(false, window, cx);
        }
        self.ai_menu_anchor = position;
        self.ai_menu_open = true;
        cx.notify();
    }

    pub fn close_ai_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.ai_menu_open {
            self.ai_menu_open = false;
            cx.notify();
        }
    }

    fn ensure_ai_expand_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ai_expand_input.is_some() {
            return;
        }
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("可选：补充扩写要求，回车开始…")
        });
        cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                let mode = this
                    .ai_expand
                    .as_ref()
                    .map(|p| p.mode)
                    .unwrap_or(ExpandMode::Standard);
                this.start_ai_expand(mode, window, cx);
            }
        })
        .detach();
        self.ai_expand_input = Some(input);
    }

    /// Open (or toggle closed) the AI expansion popover anchored below the
    /// toolbar AI icon.
    pub fn toggle_ai_expand_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ai_expand_open {
            self.close_ai_expand_popover(true, window, cx);
            return;
        }
        self.open_ai_expand_popover(window, cx);
    }

    pub fn open_ai_expand_popover(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_ai_expand_popover_at(None, None, window, cx);
    }

    /// Open the AI expansion popover anchored at `custom_anchor` (e.g. mouse
    /// position from a context menu) or below the toolbar AI icon when `None`.
    /// When `auto_mode` is `Some`, immediately starts streaming expansion.
    pub fn open_ai_expand_popover_at(
        &mut self,
        custom_anchor: Option<Point<Pixels>>,
        auto_mode: Option<ExpandMode>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.editor.clone() else {
            return;
        };
        let Some(note_id) = self.selected_id.clone() else {
            return;
        };

        self.md_tip = None;
        self.md_tip_closed_at = None;
        self.ai_menu_open = false;
        self.editor_popover = None;
        if self.link_popover_open {
            self.close_link_popover(false, window, cx);
        }

        let (selected_md, capture) = {
            let ed = editor.read(cx);
            let text = ed
                .selected_markdown()
                .or_else(|| ed.selected_plain_text())
                .unwrap_or_default();
            let capture = if text.trim().is_empty() {
                None
            } else {
                ed.capture_selection().ok()
            };
            (text, capture)
        };

        let anchor = custom_anchor
            .or_else(|| {
                self.md_tip_bounds
                    .borrow()
                    .get("md-ai")
                    .map(|b| point(b.left(), b.bottom()))
            })
            .unwrap_or_else(|| point(px(500.), px(92.)));

        let note_title = self
            .title_input
            .as_ref()
            .map(|t| t.read(cx).value().trim().to_string())
            .unwrap_or_default();

        self.ensure_ai_expand_input(window, cx);
        if let Some(input) = &self.ai_expand_input {
            input.update(cx, |s, cx| s.set_value("", window, cx));
        }

        self.ai_expand_req_seq = self.ai_expand_req_seq.wrapping_add(1);
        let req_id = self.ai_expand_req_seq;
        let initial_mode = auto_mode.unwrap_or(ExpandMode::Standard);
        self.ai_expand_scroll.set_offset(point(px(0.), px(0.)));
        self.ai_expand = Some(AiExpandPopover {
            note_id,
            note_title,
            editor,
            capture,
            selected_text: selected_md,
            mode: initial_mode,
            status: AiExpandStatus::Ready,
            output: String::new(),
            anchor,
            cancel: None,
            request_id: req_id,
        });
        self.ai_expand_open = true;

        let ready_to_run = self.config.ai.is_configured()
            && self
                .ai_expand
                .as_ref()
                .is_some_and(|p| !p.selected_text.trim().is_empty());

        if let (Some(mode), true) = (auto_mode, ready_to_run) {
            self.start_ai_expand(mode, window, cx);
            return;
        }

        if ready_to_run {
            if let Some(input) = &self.ai_expand_input {
                let handle = input.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
            }
        }
        cx.notify();
    }

    pub fn close_ai_expand_popover(
        &mut self,
        restore_focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(pop) = &mut self.ai_expand {
            if let Some(flag) = pop.cancel.take() {
                flag.store(true, Ordering::Relaxed);
            }
        }
        self.ai_expand_open = false;
        if restore_focus {
            if let Some(editor) = &self.editor {
                let handle = editor.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
            }
        }
        cx.notify();
    }

    pub fn stop_ai_expand(&mut self, cx: &mut Context<Self>) {
        if let Some(pop) = &mut self.ai_expand {
            if let Some(flag) = pop.cancel.take() {
                flag.store(true, Ordering::Relaxed);
            }
            if pop.status == AiExpandStatus::Generating {
                pop.status = if pop.output.trim().is_empty() {
                    AiExpandStatus::Ready
                } else {
                    AiExpandStatus::Done
                };
            }
        }
        cx.notify();
    }

    /// Launch streaming expansion for the captured selection in `ai_expand`.
    pub fn start_ai_expand(
        &mut self,
        mode: ExpandMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.config.ai.is_configured() {
            return;
        }
        let instruction = self
            .ai_expand_input
            .as_ref()
            .map(|i| i.read(cx).value().trim().to_string())
            .unwrap_or_default();

        self.ai_expand_req_seq = self.ai_expand_req_seq.wrapping_add(1);
        let req_id = self.ai_expand_req_seq;
        let cancel = Arc::new(AtomicBool::new(false));

        let (selected_text, note_title) = {
            let Some(pop) = &mut self.ai_expand else {
                return;
            };
            if pop.selected_text.trim().is_empty() {
                return;
            }
            if let Some(old) = pop.cancel.take() {
                old.store(true, Ordering::Relaxed);
            }
            pop.mode = mode;
            pop.status = AiExpandStatus::Generating;
            pop.output.clear();
            pop.cancel = Some(Arc::clone(&cancel));
            pop.request_id = req_id;
            (pop.selected_text.clone(), pop.note_title.clone())
        };
        self.ai_expand_scroll.set_offset(point(px(0.), px(0.)));
        cx.notify();

        let cfg = self.config.ai.clone();
        let req = ExpandRequest {
            selected_text,
            note_title,
            mode,
            instruction,
        };
        let (tx, mut rx) = unbounded::<AiStreamEvent>();

        let cancel_bg = Arc::clone(&cancel);
        std::thread::Builder::new()
            .name("stickynotes-ai-expand".into())
            .spawn(move || {
                let tx_delta = tx.clone();
                let res = ai::expand_text_stream(&cfg, &req, &cancel_bg, |delta| {
                    let _ = tx_delta.unbounded_send(AiStreamEvent::Delta(delta.to_string()));
                });
                let _ = tx.unbounded_send(AiStreamEvent::Done(res));
            })
            .ok();

        let this = cx.weak_entity();
        window
            .spawn(cx, async move |cx: &mut AsyncWindowContext| {
                while let Some(ev) = rx.next().await {
                    let cont = this.update(cx, |this, cx| {
                        let Some(pop) = &mut this.ai_expand else {
                            return false;
                        };
                        if pop.request_id != req_id {
                            return false;
                        }
                        match ev {
                            AiStreamEvent::Delta(chunk) => {
                                pop.output.push_str(&chunk);
                                cx.notify();
                                true
                            }
                            AiStreamEvent::Done(Ok(full)) => {
                                pop.cancel = None;
                                if pop.output.is_empty() {
                                    pop.output = full;
                                }
                                pop.status = AiExpandStatus::Done;
                                cx.notify();
                                false
                            }
                            AiStreamEvent::Done(Err(err)) => {
                                pop.cancel = None;
                                if cancel.load(Ordering::Relaxed) {
                                    pop.status = if pop.output.trim().is_empty() {
                                        AiExpandStatus::Ready
                                    } else {
                                        AiExpandStatus::Done
                                    };
                                } else {
                                    pop.status = AiExpandStatus::Error(err);
                                }
                                cx.notify();
                                false
                            }
                        }
                    });
                    if !matches!(cont, Ok(true)) {
                        break;
                    }
                }
            })
            .detach();
    }

    pub fn ai_expand_capture_is_current(&self, cx: &App) -> bool {
        let Some(pop) = &self.ai_expand else {
            return false;
        };
        if self.selected_id.as_deref() != Some(pop.note_id.as_str()) {
            return false;
        }
        let Some(capture) = &pop.capture else {
            return false;
        };
        pop.editor.read(cx).is_capture_current(capture)
    }

    /// Replace the captured selection with the generated Markdown (single undo step).
    pub fn apply_ai_expand_replace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pop) = &mut self.ai_expand else {
            return;
        };
        let output = pop.output.trim().to_string();
        if output.is_empty() {
            return;
        }
        let editor = pop.editor.clone();
        let Some(mut capture) = pop.capture.clone() else {
            return;
        };
        let applied = editor.update(cx, |ed, cx| {
            ed.replace_captured_markdown(&mut capture, &output, cx)
        });
        match applied {
            Ok(()) => {
                self.close_ai_expand_popover(true, window, cx);
                self.status = SyncStatus::Saved("已替换为 AI 扩写内容（Ctrl+Z 可撤销）".into());
                cx.notify();
            }
            Err(_) => {
                if let Some(pop) = &mut self.ai_expand {
                    pop.status =
                        AiExpandStatus::Error("原选区已被修改，可改为「插入到光标处」或复制结果".into());
                }
                cx.notify();
            }
        }
    }

    /// Keep the original selected text and insert the expanded Markdown below it.
    pub fn apply_ai_expand_insert_below(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pop) = &mut self.ai_expand else {
            return;
        };
        let output = pop.output.trim().to_string();
        if output.is_empty() {
            return;
        }
        let editor = pop.editor.clone();
        let Some(mut capture) = pop.capture.clone() else {
            return;
        };
        let applied = editor.update(cx, |ed, cx| {
            ed.insert_after_captured_markdown(&mut capture, &output, cx)
        });
        match applied {
            Ok(()) => {
                self.close_ai_expand_popover(true, window, cx);
                self.status = SyncStatus::Saved("已在原文下方插入 AI 扩写内容".into());
                cx.notify();
            }
            Err(_) => {
                if let Some(pop) = &mut self.ai_expand {
                    pop.status =
                        AiExpandStatus::Error("原选区已被修改，可改为「插入到光标处」或复制结果".into());
                }
                cx.notify();
            }
        }
    }

    /// Fallback insertion at the current caret when the original capture became stale.
    pub fn apply_ai_expand_at_caret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let output = self
            .ai_expand
            .as_ref()
            .map(|p| p.output.trim().to_string())
            .unwrap_or_default();
        if output.is_empty() {
            return;
        }
        let Some(editor) = self.editor.clone() else {
            return;
        };
        if editor
            .update(cx, |ed, cx| ed.insert_markdown_at_caret(&output, cx))
            .is_ok()
        {
            self.close_ai_expand_popover(true, window, cx);
            self.status = SyncStatus::Saved("已插入 AI 扩写内容到光标处".into());
            cx.notify();
        }
    }

    pub fn copy_ai_expand_output(&mut self, cx: &mut Context<Self>) {
        let output = self
            .ai_expand
            .as_ref()
            .map(|p| p.output.trim().to_string())
            .unwrap_or_default();
        if output.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(output));
        self.status = SyncStatus::Saved("已复制 AI 扩写内容".into());
        cx.notify();
    }
}

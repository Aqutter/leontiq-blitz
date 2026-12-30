use crate::{BaseDocument, node::GeneratedTextInputEvent, util::ACTION_MOD};
use blitz_traits::node_id::NodeId;
use blitz_traits::{
    SmolStr,
    events::{
        BlitzBeforeInputEvent, BlitzClipboardEvent, BlitzCompositionEvent, BlitzInputEvent,
        BlitzInputType, BlitzKeyEvent, DomEvent, DomEventData,
    },
    time::Timestamp,
};
use keyboard_types::{Key, Modifiers, NamedKey};
use markup5ever::local_name;

pub(super) enum KeyboardOrTextInputEvent {
    KeyDown(BlitzKeyEvent),
    KeyPress(BlitzKeyEvent),
    AppleStandardKeyBinding(SmolStr),
}

pub(crate) fn handle_key_or_input_event(
    doc: &mut BaseDocument,
    target: NodeId,
    event: KeyboardOrTextInputEvent,
    timestamp: Timestamp,
) {
    if let KeyboardOrTextInputEvent::KeyDown(event) = &event {
        if event.is_composing {
            return;
        }
        if event.key == Key::Named(NamedKey::Tab) {
            let backwards = event.modifiers.contains(Modifiers::SHIFT);
            if backwards {
                doc.focus_prev_node_at(timestamp);
            } else {
                doc.focus_next_node_at(timestamp);
            }
            return;
        }

        if event.state.is_pressed()
            && event.modifiers.contains(ACTION_MOD)
            && let Key::Character(key) = &event.key
        {
            let data = match key.as_str() {
                "c" | "C" => Some(DomEventData::Copy(BlitzClipboardEvent::for_copy_or_cut())),
                "x" | "X" => Some(DomEventData::Cut(BlitzClipboardEvent::for_copy_or_cut())),
                "v" | "V" => {
                    let _ = doc.shell_provider.request_clipboard_text();
                    return;
                }
                _ => None,
            };
            if let Some(data) = data {
                let target = doc
                    .focus_node_id
                    .or_else(|| doc.find_body_node().map(|body| body.id))
                    .unwrap_or(target);
                doc.queue_ua_event(target, data, timestamp);
                return;
            }
        }

        // Text insertion is the default action of the `keypress` event
        if event.generates_keypress() {
            doc.queue_ua_event(target, DomEventData::KeyPress(event.clone()), timestamp);
            return;
        }
    }

    // LEONTIQ PATCH: keys which scroll
    if let KeyboardOrTextInputEvent::KeyDown(key) | KeyboardOrTextInputEvent::KeyPress(key) = &event
        && key.state.is_pressed()
        && let Some(scroll) = KeyScroll::from_key(key)
        && handle_scroll_key(doc, key, scroll, timestamp)
    {
        return;
    }

    if let Some(node_id) = doc.focus_node_id {
        if target != node_id {
            return;
        }

        let node = &mut doc.nodes[node_id];
        let Some(element_data) = node.element_data_mut() else {
            return;
        };

        if let Some(input_data) = element_data.text_input_data_mut() {
            let previous_selection = input_data.selection_endpoints();
            let generated_event = match event {
                KeyboardOrTextInputEvent::KeyDown(blitz_key_event) => input_data
                    .apply_keydown_event(
                        &mut doc.font_ctx.lock().unwrap(),
                        &mut doc.layout_ctx,
                        blitz_key_event,
                    ),
                KeyboardOrTextInputEvent::KeyPress(blitz_key_event) => {
                    input_data.apply_keypress_event(blitz_key_event)
                }
                KeyboardOrTextInputEvent::AppleStandardKeyBinding(command) => input_data
                    .apply_apple_standard_keybinding(
                        &mut doc.font_ctx.lock().unwrap(),
                        &mut doc.layout_ctx,
                        &command,
                    ),
            };

            let (selection_changed, selection) = input_data.selection_change_events(
                previous_selection,
                matches!(generated_event, Some(GeneratedTextInputEvent::Select)),
            );
            if let Some(selection) = selection {
                doc.queue_ua_event(node_id, DomEventData::Select(selection), timestamp);
            }
            if let Some(generated_event) = generated_event {
                doc.apply_generated_text_input_event(node_id, generated_event, timestamp);
            }
            if selection_changed {
                doc.queue_selectionchange(node_id, timestamp);
            }
        }
    }
}

/// How far a key scrolls. The sign is the direction of the scroll offset.
#[derive(Clone, Copy)]
pub(crate) enum KeyScroll {
    LineX(f64),
    LineY(f64),
    Page(f64),
    Document(f64),
}

impl KeyScroll {
    fn from_key(event: &BlitzKeyEvent) -> Option<Self> {
        let mods = event.modifiers & (Modifiers::CONTROL | Modifiers::ALT | Modifiers::META);
        let shift = event.modifiers.contains(Modifiers::SHIFT);
        let scroll = match &event.key {
            Key::Character(c) if c == " " => Self::Page(if shift { -1.0 } else { 1.0 }),
            Key::Named(NamedKey::PageUp) => Self::Page(-1.0),
            Key::Named(NamedKey::PageDown) => Self::Page(1.0),
            Key::Named(NamedKey::Home) => Self::Document(-1.0),
            Key::Named(NamedKey::End) => Self::Document(1.0),
            _ if shift => return None,
            Key::Named(NamedKey::ArrowLeft) => Self::LineX(-1.0),
            Key::Named(NamedKey::ArrowRight) => Self::LineX(1.0),
            Key::Named(NamedKey::ArrowUp) => Self::LineY(-1.0),
            Key::Named(NamedKey::ArrowDown) => Self::LineY(1.0),
            _ => return None,
        };
        let allowed = match scroll {
            Self::Document(_) => mods.is_empty() || mods == Modifiers::CONTROL,
            _ => mods.is_empty(),
        };
        allowed.then_some(scroll)
    }
}

/// Handle a scroll key, unless the focused control has its own use for it. Returns whether the
/// key was handled.
fn handle_scroll_key(
    doc: &mut BaseDocument,
    key: &BlitzKeyEvent,
    scroll: KeyScroll,
    timestamp: Timestamp,
) -> bool {
    let is_space = matches!(key.key, Key::Character(_));
    if let Some(node_id) = doc.focus_node_id
        && let Some(node) = doc.nodes.get(node_id)
        && let Some(element) = node.element_data()
    {
        if let Some(input) = element.text_input_data() {
            let KeyScroll::Page(direction) = scroll else {
                return false;
            };
            if is_space {
                return false;
            }
            if input.is_multiline {
                // Move the caret by a page, which scrolls the text along with it
                let height = node.final_layout().content_box_height() * PAGE_FRACTION as f32;
                let line_height = input
                    .editor
                    .try_layout()
                    .and_then(|layout| Some(layout.lines().next()?.metrics().line_height))
                    .map_or(height, |line| line / input.editor.scale());
                let lines = (height / line_height.max(1.0)).floor().max(1.0) as usize;
                let shift = key.modifiers.contains(Modifiers::SHIFT);
                doc.with_text_input(node_id, |mut driver| {
                    for _ in 0..lines {
                        match (direction < 0.0, shift) {
                            (true, true) => driver.select_up(),
                            (true, false) => driver.move_up(),
                            (false, true) => driver.select_down(),
                            (false, false) => driver.move_down(),
                        }
                    }
                });
                doc.clamp_text_input_scroll(node_id);
                doc.shell_provider.request_redraw();
                return true;
            }
        } else {
            let tag = &element.name.local;
            let is_input = *tag == local_name!("input");
            let ty = element.attr(local_name!("type")).unwrap_or("");
            // Space activates these controls, and the other keys change these controls' value
            let has_own_use = if is_space {
                is_input
                    || *tag == local_name!("button")
                    || *tag == local_name!("select")
                    || *tag == local_name!("summary")
            } else {
                *tag == local_name!("select") || is_input && matches!(ty, "radio" | "range")
            };
            if has_own_use {
                return false;
            }
        }
    }
    // As in Chrome: the focused element's scroller, or else that of the last click
    let start = doc.focus_node_id.or(doc.mousedown_node_id);
    doc.scroll_by_key(start, scroll, timestamp);
    true
}

/// The part of a scroller's height that a page key scrolls, as in Chrome
pub(crate) const PAGE_FRACTION: f64 = 0.875;

pub(crate) fn handle_before_input_event(
    doc: &mut BaseDocument,
    target: NodeId,
    event: &BlitzBeforeInputEvent,
    timestamp: Timestamp,
    default_prevented: bool,
) {
    let Some(node) = doc.nodes.get_mut(target) else {
        return;
    };
    let Some(input_data) = node
        .element_data_mut()
        .and_then(|el| el.text_input_data_mut())
    else {
        return;
    };

    if event.input_type == BlitzInputType::DeleteByCut {
        let Some(text) = input_data.editor.selected_text() else {
            return;
        };
        let _ = doc.shell_provider.set_clipboard_text(text.to_owned());
    }
    if !default_prevented {
        let previous = input_data.selection_endpoints();
        let input = input_data.apply_before_input_event(
            &mut doc.font_ctx.lock().unwrap(),
            &mut doc.layout_ctx,
            event,
        );
        let selection_changed = input_data.selection_endpoints() != previous;
        if let Some(input) = input {
            doc.apply_generated_text_input_event(target, input, timestamp);
        }
        if selection_changed {
            doc.queue_selectionchange(target, timestamp);
        }
    }
    doc.finish_ime_commit(target, event, timestamp);
}

impl BaseDocument {
    pub(super) fn handle_clipboard_event(&mut self, event: &DomEvent, default_prevented: bool) {
        if !event.is_trusted() {
            return;
        }

        let input = self
            .get_node(event.target)
            .and_then(|node| node.element_data())
            .and_then(|el| el.text_input_data());
        let before_input = match &event.data {
            DomEventData::Copy(data) | DomEventData::Cut(data) if default_prevented => {
                if let Some(text) = data.clipboard_data().get_data("text/plain") {
                    let _ = self.shell_provider.set_clipboard_text(text);
                }
                None
            }
            DomEventData::Copy(_) => {
                let text = match input {
                    Some(input) => input.editor.selected_text().map(str::to_owned),
                    None => self.get_selected_text(),
                };
                if let Some(text) = text {
                    let _ = self.shell_provider.set_clipboard_text(text);
                }
                None
            }
            DomEventData::Cut(_) => input
                .filter(|input| input.editor.selected_text().is_some())
                .map(|input| input.before_input_event(BlitzInputType::DeleteByCut, None, false)),
            DomEventData::Paste(data) if !default_prevented => input.and_then(|input| {
                let text = data.clipboard_data().get_data("text/plain")?;
                Some(input.before_input_event(
                    BlitzInputType::InsertFromPaste,
                    Some(SmolStr::from(text)),
                    false,
                ))
            }),
            _ => None,
        };
        if let Some(before_input) = before_input {
            self.queue_ua_event(
                event.target,
                DomEventData::BeforeInput(before_input),
                event.timestamp,
            );
        }
    }

    pub(crate) fn apply_generated_text_input_event(
        &mut self,
        node_id: NodeId,
        event: GeneratedTextInputEvent,
        timestamp: Timestamp,
    ) {
        let node = &mut self.nodes[node_id];
        let element_data = node
            .element_data_mut()
            .expect("apply_generated_text_input_event called on a node that is not an element");
        let input_data = element_data
            .text_input_data_mut()
            .expect("apply_generated_text_input_event called on a node that is not a text input");

        match event {
            GeneratedTextInputEvent::BeforeInput(before_input) => {
                self.queue_ua_event(node_id, DomEventData::BeforeInput(before_input), timestamp);
            }
            GeneratedTextInputEvent::Input => {
                let value = input_data.editor.raw_text().to_string();
                self.queue_ua_event(
                    node_id,
                    DomEventData::Input(BlitzInputEvent { value }),
                    timestamp,
                );
                self.shell_provider.request_redraw();
            }
            GeneratedTextInputEvent::CompositionStart => self.queue_ua_event(
                node_id,
                DomEventData::CompositionStart(BlitzCompositionEvent {
                    data: SmolStr::default(),
                }),
                timestamp,
            ),
            GeneratedTextInputEvent::CompositionUpdate(data) => self.queue_ua_event(
                node_id,
                DomEventData::CompositionUpdate(BlitzCompositionEvent { data }),
                timestamp,
            ),
            GeneratedTextInputEvent::CompositionEnd(data) => self.queue_ua_event(
                node_id,
                DomEventData::CompositionEnd(BlitzCompositionEvent { data }),
                timestamp,
            ),
            GeneratedTextInputEvent::Select | GeneratedTextInputEvent::PreEditChange => {
                self.shell_provider.request_redraw();
            }
            GeneratedTextInputEvent::SelectionChange => {
                self.queue_selectionchange(node_id, timestamp);
            }
            GeneratedTextInputEvent::Submit => {
                self.commit_focused_input_change(node_id, timestamp);
                implicit_form_submission(self, node_id, timestamp);
            }
        }
        self.flush_placeholder_shown(node_id);
    }
}

/// https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#field-that-blocks-implicit-submission
fn implicit_form_submission(doc: &mut BaseDocument, text_target: NodeId, timestamp: Timestamp) {
    let Some(form_owner_id) = doc.controls_to_form.get(&text_target).copied() else {
        return;
    };
    if doc
        .controls_to_form
        .iter()
        .filter(|(_control_id, form_id)| **form_id == form_owner_id)
        .filter_map(|(control_id, _)| doc.nodes[*control_id].element_data())
        .filter(|element_data| {
            element_data.attr(local_name!("type")).is_some_and(|t| {
                matches!(
                    t,
                    "text"
                        | "search"
                        | "email"
                        | "url"
                        | "tel"
                        | "password"
                        | "date"
                        | "month"
                        | "week"
                        | "time"
                        | "datetime-local"
                        | "number"
                )
            })
        })
        .count()
        > 1
    {
        return;
    }

    doc.queue_submit_form(form_owner_id, None, timestamp);
}

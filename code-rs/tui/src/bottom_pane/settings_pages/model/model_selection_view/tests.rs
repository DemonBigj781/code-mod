use super::*;
use crate::app_event::{AppEvent, Redacted};
use crate::app_event_sender::AppEventSender;
use crate::bottom_pane::settings_pages::model::ModelSelectionTarget;
use crate::bottom_pane::settings_pages::model::model_selection_state::{
    DirectProviderModelCatalog, EntryKind,
};
use code_common::model_presets::{ModelPreset, ReasoningEffortPreset};
use code_core::WireApi;
use code_core::config_types::{ContextMode, ReasoningEffort};
use code_core::remote_models::RemoteModelsStatus;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use std::sync::mpsc;

fn preset(model: &str) -> ModelPreset {
    preset_with_effort(model, ReasoningEffort::Medium)
}

fn preset_with_effort(model: &str, effort: ReasoningEffort) -> ModelPreset {
    ModelPreset {
        id: model.to_string(),
        model: model.to_string(),
        display_name: model.to_string(),
        description: format!("preset for {model}"),
        default_reasoning_effort: effort.into(),
        supported_reasoning_efforts: vec![ReasoningEffortPreset {
            effort: effort.into(),
            description: effort.to_string().to_ascii_lowercase(),
        }],
        supported_text_verbosity: &[],
        is_default: false,
        upgrade: None,
        pro_only: false,
        show_in_picker: true,
    }
}

fn rendered_text(view: &ModelSelectionView, area: Rect) -> String {
    let mut buf = Buffer::empty(area);
    view.content_only().render(area, &mut buf);
    (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn openrouter_catalog_renders_free_before_paid() {
    let mut view = make_view(ModelSelectionTarget::Session, Vec::new());
    view.update_direct_provider_catalogs(vec![DirectProviderModelCatalog {
        provider_id: "OpenRouter".to_owned(),
        display_name: "OpenRouter".to_owned(),
        status: RemoteModelsStatus::Fresh,
        presets: vec![preset("vendor/paid"), preset("vendor/free:free")],
    }]);

    let rendered = rendered_text(&view, Rect::new(0, 0, 100, 60));
    let free_heading = rendered.find("Free").expect("Free heading");
    let free_model = rendered.find("vendor/free:free").expect("free model");
    let paid_heading = rendered.find("Paid").expect("Paid heading");
    let paid_model = rendered.find("vendor/paid").expect("paid model");
    assert!(free_heading < free_model);
    assert!(free_model < paid_heading);
    assert!(paid_heading < paid_model);
}

fn make_view(target: ModelSelectionTarget, presets: Vec<ModelPreset>) -> ModelSelectionView {
    make_view_with_model(target, "gpt-5.4", presets)
}

fn make_view_with_model(
    target: ModelSelectionTarget,
    current_model: &str,
    presets: Vec<ModelPreset>,
) -> ModelSelectionView {
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    ModelSelectionView::new(
        ModelSelectionViewParams {
            presets,
            current_model: current_model.to_string(),
            current_model_provider_id: Some("openai".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: None,
            current_context_window: Some(1_047_576),
            current_auto_compact_token_limit: Some(942_818),
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: Vec::new(),
            target,
        },
        AppEventSender::new(tx),
    )
}

#[test]
fn session_initial_selection_prefers_first_preset_after_fast_mode() {
    let view = make_view(ModelSelectionTarget::Session, vec![preset("gpt-5.3-codex")]);
    assert_eq!(view.selected_index, 5);
}

#[test]
fn session_initial_selection_with_no_presets_uses_fast_mode() {
    let view = make_view(ModelSelectionTarget::Session, Vec::new());
    assert_eq!(view.selected_index, 0);
}

#[test]
fn entry_count_includes_fast_mode() {
    let view = make_view(ModelSelectionTarget::Session, vec![preset("gpt-5.3-codex")]);
    assert_eq!(view.entry_count(), 7);
}

#[test]
fn presets_sort_gpt_5_5_above_gpt_5_4() {
    let view = make_view(
        ModelSelectionTarget::Session,
        vec![preset("gpt-5.4"), preset("gpt-5.3-codex"), preset("gpt-5.5")],
    );

    let first_model = view
        .data
        .entries()
        .into_iter()
        .find_map(|entry| match entry {
            EntryKind::Preset(idx) => Some(view.data.flat_presets[idx].model.as_str()),
            _ => None,
        })
        .expect("first preset entry");

    assert_eq!(first_model, "gpt-5.5");
}

#[test]
fn sorted_presets_keep_the_current_model_selected() {
    let view = make_view(
        ModelSelectionTarget::Session,
        vec![preset("gpt-5.3-codex"), preset("gpt-5.4")],
    );

    let selected = view
        .data
        .entry_at(view.selected_index)
        .expect("selected entry");
    let EntryKind::Preset(preset_index) = selected else {
        panic!("expected selected preset, got {selected:?}");
    };

    assert_eq!(view.data.flat_presets[preset_index].model, "gpt-5.4");
}

#[test]
fn get_entry_line_accounts_for_header_and_fast_block() {
    let view = make_view(ModelSelectionTarget::Session, vec![preset("gpt-5.3-codex")]);
    assert_eq!(view.data.entry_line(0), 5);
    assert_eq!(view.data.entry_line(1), 11);
    assert_eq!(view.data.entry_line(2), 12);
    assert_eq!(view.data.entry_line(3), 13);
    let order = view.data.compaction_order_entry_index().expect("compaction order row");
    assert_eq!(view.data.entry_at(order), Some(EntryKind::CompactionOrder));
    assert_eq!(view.data.entry_line(order), 14);
    let entries = view.data.entries();
    let preset = entries.iter().position(|entry| matches!(entry, EntryKind::Preset(_)))
        .expect("model preset row");
    let add_provider = entries.iter().position(|entry| *entry == EntryKind::AddDirectProvider)
        .expect("add provider row");
    assert_eq!(view.data.entry_line(preset), 18);
    assert_eq!(view.data.entry_line(add_provider), 21);
}

#[test]
fn context_mode_intro_mentions_auto_trigger_and_billing() {
    let lines = ModelSelectionData::context_mode_intro_lines();
    assert!(lines[1].contains("pre-turn compaction checks"));
    assert!(lines[1].contains("272,000"));
    assert!(lines[1].contains("2x input"));
    assert!(lines[1].contains("1.5x output"));
}

#[test]
fn vim_navigation_keys_move_selection() {
    let mut view = make_view(
        ModelSelectionTarget::Session,
        vec![preset("gpt-5.3-codex"), preset("gpt-5.4")],
    );

    assert_eq!(view.selected_index, 5);
    view.selected_index = view.entry_count() - 1;
    assert!(view.handle_key_event_direct(KeyEvent::from(KeyCode::Char('j'))));
    assert_eq!(view.selected_index, 0);
    assert!(view.handle_key_event_direct(KeyEvent::from(KeyCode::Char('k'))));
    assert_eq!(view.selected_index, view.entry_count() - 1);
}

#[test]
fn vim_navigation_keys_require_no_modifiers() {
    let mut view = make_view(
        ModelSelectionTarget::Session,
        vec![preset("gpt-5.3-codex"), preset("gpt-5.4")],
    );

    assert_eq!(view.selected_index, 5);
    assert!(
        !view.handle_key_event_direct(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL,))
    );
    assert_eq!(view.selected_index, 5);
    assert!(
        !view.handle_key_event_direct(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL,))
    );
    assert_eq!(view.selected_index, 5);
}

#[test]
fn selecting_preset_updates_local_current_model_state() {
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: vec![preset_with_effort("gpt-5.3-codex", ReasoningEffort::High)],
            current_model: "gpt-5.4".to_string(),
            current_model_provider_id: Some("openai".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: None,
            current_context_window: Some(1_047_576),
            current_auto_compact_token_limit: Some(942_818),
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: Vec::new(),
            target: ModelSelectionTarget::Session,
        },
        AppEventSender::new(tx),
    );

    let preset = view.data.entries().iter().position(|entry| {
        matches!(entry, EntryKind::Preset(index)
            if view.data.flat_presets[*index].model == "gpt-5.3-codex"
                && view.data.flat_presets[*index].effort == ReasoningEffort::High)
    }).expect("high-effort GPT-5.3 preset");
    view.select_item(preset);

    assert_eq!(view.data.current.current_model, "gpt-5.3-codex");
    assert_eq!(view.data.current.current_effort, ReasoningEffort::High);
    assert!(!view.data.current.use_chat_model);
}

#[test]
fn selecting_follow_chat_updates_local_follow_chat_state() {
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: vec![preset("gpt-5.3-codex")],
            current_model: "gpt-5.4".to_string(),
            current_model_provider_id: Some("openai".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: None,
            current_context_window: Some(1_047_576),
            current_auto_compact_token_limit: Some(942_818),
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: Vec::new(),
            target: ModelSelectionTarget::Review,
        },
        AppEventSender::new(tx),
    );

    view.select_item(0);

    assert!(view.data.current.use_chat_model);
}

#[test]
fn selecting_context_mode_sends_session_context_mode_update() {
    let (tx, rx) = mpsc::channel::<AppEvent>();
    let mut view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: vec![preset("gpt-5.4")],
            current_model: "gpt-5.4".to_string(),
            current_model_provider_id: Some("openai".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: Some(ContextMode::Disabled),
            current_context_window: Some(272_000),
            current_auto_compact_token_limit: Some(244_800),
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: Vec::new(),
            target: ModelSelectionTarget::Session,
        },
        AppEventSender::new(tx),
    );

    view.select_item(1);

    assert_eq!(view.data.current.current_context_mode, Some(ContextMode::OneM));
    assert_eq!(view.data.current.current_context_window, Some(1_047_576));
    assert_eq!(view.data.current.current_auto_compact_token_limit, Some(942_818));
    match rx.recv().expect("context mode event") {
        AppEvent::UpdateSessionContextModeSelection { context_mode } => {
            assert_eq!(context_mode, Some(ContextMode::OneM));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn hit_testing_tracks_visible_scroll_slice() {
    let mut view = make_view(
        ModelSelectionTarget::Session,
        vec![
            preset_with_effort("gpt-5.4", ReasoningEffort::Medium),
            preset_with_effort("gpt-5.4", ReasoningEffort::High),
        ],
    );
    let area = Rect::new(0, 0, 60, 12);
    let mut buf = Buffer::empty(area);

    let context_window = view.data.context_window_entry_index().expect("context window row");
    let auto_compact = view.data.auto_compact_entry_index().expect("auto-compact row");
    let order = view.data.compaction_order_entry_index().expect("compaction order row");
    view.scroll_offset = view.selected_body_line(context_window);
    view.content_only().render(area, &mut buf);
    let layout = view
        .page()
        .layout_in_chrome(crate::bottom_pane::chrome::ChromeMode::ContentOnly, area)
        .expect("layout");

    let x = layout.body.x.saturating_add(2);
    let y0 = layout.body.y;
    assert_eq!(view.hit_test_in_body(layout.body, x, y0), Some(context_window));
    assert_eq!(
        view.hit_test_in_body(layout.body, x, y0.saturating_add(1)),
        Some(auto_compact)
    );
    assert_eq!(view.hit_test_in_body(layout.body, x, y0.saturating_add(2)), Some(order));
    assert_eq!(view.hit_test_in_body(layout.body, x, y0.saturating_add(3)), None);
}

#[test]
fn ensure_selected_visible_uses_body_rows() {
    let mut view = make_view(
        ModelSelectionTarget::Session,
        vec![preset("gpt-5.3-codex"), preset("gpt-5.4"), preset("gpt-5.5")],
    );

    view.visible_body_rows.set(2);
    view.selected_index = 6;
    view.ensure_selected_visible();

    assert_eq!(view.scroll_offset, view.selected_body_line(6).saturating_sub(1));
}

#[test]
fn render_without_frame_draws_summary_in_header_area() {
    let view = make_view(ModelSelectionTarget::Session, vec![preset("gpt-5.3-codex")]);
    let area = Rect::new(0, 0, 60, 12);
    let mut buf = Buffer::empty(area);

    view.content_only().render(area, &mut buf);

    let top_row: String = (0..area.width).map(|x| buf[(x, 0)].symbol()).collect();
    assert!(top_row.contains("Current model:"));
}

#[test]
fn content_only_hit_testing_uses_content_geometry_not_framed_geometry() {
    let view = make_view(ModelSelectionTarget::Session, vec![preset("gpt-5.3-codex")]);
    let area = Rect::new(0, 0, 40, 12);

    let content_layout = view
        .page()
        .layout_in_chrome(crate::bottom_pane::chrome::ChromeMode::ContentOnly, area)
        .expect("layout");
    let framed_layout = view
        .page()
        .layout_in_chrome(crate::bottom_pane::chrome::ChromeMode::Framed, area)
        .expect("layout");

    let x = content_layout.body.x;
    let y = content_layout.body.y.saturating_add(2); // Fast Mode selectable row

    assert_eq!(view.hit_test_in_body(content_layout.body, x, y), Some(0));
    assert_eq!(view.hit_test_in_body(framed_layout.body, x, y), None);
}

#[test]
fn session_fast_mode_is_hidden_for_non_gpt_5_4_models() {
    let view = make_view_with_model(
        ModelSelectionTarget::Session,
        "gpt-5.4-mini",
        vec![preset("gpt-5.4-mini")],
    );

    assert_eq!(view.selected_index, 4);
    assert_eq!(view.entry_count(), 6);
    assert_eq!(view.data.entry_at(0), Some(EntryKind::ContextMode));
}

#[test]
fn typing_digit_on_context_window_row_opens_edit_mode() {
    let mut view = make_view(ModelSelectionTarget::Session, vec![preset("gpt-5.3-codex")]);
    view.selected_index = 2;

    assert!(view.handle_key_event_direct(KeyEvent::from(KeyCode::Char('5'))));

    match &view.mode {
        ViewMode::Edit {
            target,
            field,
            error,
        } => {
            assert_eq!(*target, EditTarget::ContextWindow);
            assert_eq!(field.text(), "5");
            assert!(error.is_none());
        }
        other => panic!("unexpected mode: {other:?}"),
    }
}

#[test]
fn adjusting_auto_compact_row_sends_context_settings_event() {
    let (tx, rx) = mpsc::channel::<AppEvent>();
    let mut view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: vec![preset("gpt-5.4")],
            current_model: "gpt-5.4".to_string(),
            current_model_provider_id: Some("openai".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: Some(ContextMode::Auto),
            current_context_window: Some(500_000),
            current_auto_compact_token_limit: Some(450_000),
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: Vec::new(),
            target: ModelSelectionTarget::Session,
        },
        AppEventSender::new(tx),
    );
    view.selected_index = 3;

    assert!(view.handle_key_event_direct(KeyEvent::from(KeyCode::Right)));

    assert_eq!(view.data.current.current_auto_compact_token_limit, Some(475_000));
    match rx.recv().expect("context settings event") {
        AppEvent::UpdateSessionContextSettingsSelection {
            context_mode,
            context_window,
            auto_compact_token_limit,
        } => {
            assert_eq!(context_mode, Some(ContextMode::Auto));
            assert_eq!(context_window, Some(500_000));
            assert_eq!(auto_compact_token_limit, Some(475_000));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn ctrl_s_in_main_persists_current_context_settings() {
    let (tx, rx) = mpsc::channel::<AppEvent>();
    let mut view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: vec![preset("gpt-5.4")],
            current_model: "gpt-5.4".to_string(),
            current_model_provider_id: Some("openai".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: Some(ContextMode::Auto),
            current_context_window: Some(500_000),
            current_auto_compact_token_limit: Some(450_000),
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: Vec::new(),
            target: ModelSelectionTarget::Session,
        },
        AppEventSender::new(tx),
    );

    assert!(view.handle_key_event_direct(KeyEvent::new(
        KeyCode::Char('s'),
        KeyModifiers::CONTROL
    )));

    match rx.recv().expect("persist event") {
        AppEvent::PersistSessionContextSettings {
            context_window,
            auto_compact_token_limit,
        } => {
            assert_eq!(context_window, Some(500_000));
            assert_eq!(auto_compact_token_limit, Some(450_000));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn ctrl_s_in_edit_saves_and_persists_context_settings() {
    let (tx, rx) = mpsc::channel::<AppEvent>();
    let mut view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: vec![preset("gpt-5.4")],
            current_model: "gpt-5.4".to_string(),
            current_model_provider_id: Some("openai".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: Some(ContextMode::Auto),
            current_context_window: Some(500_000),
            current_auto_compact_token_limit: Some(400_000),
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: Vec::new(),
            target: ModelSelectionTarget::Session,
        },
        AppEventSender::new(tx),
    );

    view.open_edit_for(EditTarget::AutoCompact, true);
    if let ViewMode::Edit { field, .. } = &mut view.mode {
        field.set_text("90%");
    } else {
        panic!("expected edit mode");
    }

    assert!(view.handle_key_event_direct(KeyEvent::new(
        KeyCode::Char('s'),
        KeyModifiers::CONTROL
    )));
    assert!(matches!(view.mode, ViewMode::Main));

    match rx.recv().expect("context settings event") {
        AppEvent::UpdateSessionContextSettingsSelection {
            context_mode,
            context_window,
            auto_compact_token_limit,
        } => {
            assert_eq!(context_mode, Some(ContextMode::Auto));
            assert_eq!(context_window, Some(500_000));
            assert_eq!(auto_compact_token_limit, Some(450_000));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    match rx.recv().expect("persist event") {
        AppEvent::PersistSessionContextSettings {
            context_window,
            auto_compact_token_limit,
        } => {
            assert_eq!(context_window, Some(500_000));
            assert_eq!(auto_compact_token_limit, Some(450_000));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn editing_auto_compact_accepts_percent_of_context_window() {
    let (tx, rx) = mpsc::channel::<AppEvent>();
    let mut view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: vec![preset("gpt-5.4")],
            current_model: "gpt-5.4".to_string(),
            current_model_provider_id: Some("openai".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: Some(ContextMode::Auto),
            current_context_window: Some(500_000),
            current_auto_compact_token_limit: Some(400_000),
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: Vec::new(),
            target: ModelSelectionTarget::Session,
        },
        AppEventSender::new(tx),
    );

    assert!(view.save_edit_value(EditTarget::AutoCompact, "90%").is_ok());

    match rx.recv().expect("event") {
        AppEvent::UpdateSessionContextSettingsSelection {
            context_mode,
            context_window,
            auto_compact_token_limit,
        } => {
            assert_eq!(context_mode, Some(ContextMode::Auto));
            assert_eq!(context_window, Some(500_000));
            assert_eq!(auto_compact_token_limit, Some(450_000));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn editing_auto_compact_accepts_ratio_of_context_window() {
    let (tx, rx) = mpsc::channel::<AppEvent>();
    let mut view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: vec![preset("gpt-5.4")],
            current_model: "gpt-5.4".to_string(),
            current_model_provider_id: Some("openai".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: Some(ContextMode::Auto),
            current_context_window: Some(500_000),
            current_auto_compact_token_limit: Some(450_000),
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: Vec::new(),
            target: ModelSelectionTarget::Session,
        },
        AppEventSender::new(tx),
    );

    assert!(view.save_edit_value(EditTarget::AutoCompact, "4/5").is_ok());

    match rx.recv().expect("event") {
        AppEvent::UpdateSessionContextSettingsSelection {
            context_mode,
            context_window,
            auto_compact_token_limit,
        } => {
            assert_eq!(context_mode, Some(ContextMode::Auto));
            assert_eq!(context_window, Some(500_000));
            assert_eq!(auto_compact_token_limit, Some(400_000));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn editing_auto_compact_percent_requires_context_window() {
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: vec![preset("gpt-5.4")],
            current_model: "gpt-5.4".to_string(),
            current_model_provider_id: Some("openai".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: Some(ContextMode::Auto),
            current_context_window: None,
            current_auto_compact_token_limit: None,
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: Vec::new(),
            target: ModelSelectionTarget::Session,
        },
        AppEventSender::new(tx),
    );

    let err = view
        .save_edit_value(EditTarget::AutoCompact, "90%")
        .expect_err("error");
    assert!(err.contains("context window"));
}

fn direct_catalog(
    provider_id: &str,
    display_name: &str,
    status: RemoteModelsStatus,
    models: &[&str],
) -> DirectProviderModelCatalog {
    DirectProviderModelCatalog {
        provider_id: provider_id.to_owned(),
        display_name: display_name.to_owned(),
        status,
        presets: models.iter().map(|model| preset(model)).collect(),
    }
}

#[test]
fn direct_provider_endpoint_equal_model_ids_emit_provider_qualified_events() {
    let catalogs = vec![
        direct_catalog(
            "direct-company-a",
            "Company A",
            RemoteModelsStatus::Fresh,
            &["shared-model"],
        ),
        direct_catalog(
            "direct-company-b",
            "Company B",
            RemoteModelsStatus::Stale,
            &["shared-model"],
        ),
    ];
    let (tx, rx) = mpsc::channel::<AppEvent>();
    let mut view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: Vec::new(),
            current_model: "shared-model".to_owned(),
            current_model_provider_id: Some("direct-company-a".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: None,
            current_context_window: None,
            current_auto_compact_token_limit: None,
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: catalogs,
            target: ModelSelectionTarget::Session,
        },
        AppEventSender::new(tx),
    );

    let direct_entries: Vec<(usize, String)> = view
        .data
        .entries()
        .into_iter()
        .enumerate()
        .filter_map(|(entry_index, entry)| match entry {
            EntryKind::Preset(preset_index) => view.data.flat_presets[preset_index]
                .provider_id
                .clone()
                .map(|provider_id| (entry_index, provider_id)),
            _ => None,
        })
        .collect();
    assert_eq!(
        direct_entries.iter().map(|(_, provider)| provider.as_str()).collect::<Vec<_>>(),
        vec!["direct-company-a", "direct-company-b"],
    );
    let order = view.data.compaction_order_entry_index().expect("compaction order row");
    assert!(direct_entries.iter().all(|(index, _)| *index > order));

    for (entry_index, _) in &direct_entries {
        view.select_item(*entry_index);
    }

    let selected_providers: Vec<String> = rx
        .try_iter()
        .filter_map(|event| match event {
            AppEvent::UpdateModelSelection {
                model,
                model_provider_id,
                ..
            } => {
                assert_eq!(model, "shared-model");
                model_provider_id
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        selected_providers,
        vec!["direct-company-a".to_owned(), "direct-company-b".to_owned(),],
    );
}

#[test]
fn direct_provider_endpoint_refresh_keeps_sorted_ordinary_selection() {
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let mut view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: vec![preset("gpt-5.3-codex"), preset("gpt-5.4")],
            current_model: "gpt-5.4".to_owned(),
            current_model_provider_id: Some("openai".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: None,
            current_context_window: None,
            current_auto_compact_token_limit: None,
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: Vec::new(),
            target: ModelSelectionTarget::Session,
        },
        AppEventSender::new(tx),
    );

    view.update_direct_provider_catalogs(vec![direct_catalog(
        "direct-local",
        "LocalAI",
        RemoteModelsStatus::Fresh,
        &["local-model"],
    )]);

    let selected = view
        .data
        .entry_at(view.selected_index)
        .expect("selected entry after refresh");
    let EntryKind::Preset(preset_index) = selected else {
        panic!("expected selected preset, got {selected:?}");
    };
    let selected_preset = &view.data.flat_presets[preset_index];
    assert_eq!(selected_preset.provider_id, None);
    assert_eq!(selected_preset.model, "gpt-5.4");
}

#[test]
fn direct_provider_endpoint_render_groups_catalog_state_without_worker_counts() {
    let (tx, _rx) = mpsc::channel::<AppEvent>();
    let view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: Vec::new(),
            current_model: "local-model".to_owned(),
            current_model_provider_id: Some("direct-local".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: None,
            current_context_window: None,
            current_auto_compact_token_limit: None,
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: vec![
                direct_catalog(
                    "direct-local",
                    "LocalAI",
                    RemoteModelsStatus::Fresh,
                    &["local-model"],
                ),
                direct_catalog(
                    "direct-gateway",
                    "Company Gateway",
                    RemoteModelsStatus::AuthenticationError {
                        message: "invalid key".to_owned(),
                    },
                    &["gateway-model"],
                ),
                direct_catalog(
                    "direct-stale",
                    "Stale Endpoint",
                    RemoteModelsStatus::Stale,
                    &["stale-model"],
                ),
                direct_catalog(
                    "direct-loading",
                    "Loading Endpoint",
                    RemoteModelsStatus::Loading,
                    &["loading-model"],
                ),
                direct_catalog(
                    "direct-offline",
                    "Offline Endpoint",
                    RemoteModelsStatus::ConnectionError {
                        message: "connection refused".to_owned(),
                    },
                    &["offline-model"],
                ),
            ],
            target: ModelSelectionTarget::Session,
        },
        AppEventSender::new(tx),
    );
    let area = Rect::new(0, 0, 100, 40);
    let mut buf = Buffer::empty(area);

    view.content_only().render(area, &mut buf);

    let rendered = (0..area.height)
        .map(|y| {
            (0..area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("LocalAI"));
    assert!(rendered.contains("fresh"));
    assert!(rendered.contains("Company Gateway"));
    assert!(rendered.contains("authentication failed"));
    assert!(rendered.contains("Stale Endpoint"));
    assert!(rendered.contains("stale cache"));
    assert!(rendered.contains("Loading Endpoint"));
    assert!(rendered.contains("loading"));
    assert!(rendered.contains("Offline Endpoint"));
    assert!(rendered.contains("connection failed"));
    assert!(rendered.contains("local-model"));
    assert!(rendered.contains("gateway-model"));
    assert!(!rendered.to_ascii_lowercase().contains("worker"));
}

#[test]
fn direct_provider_endpoint_action_opens_inline_form_with_chat_default() {
    let mut view = make_view(ModelSelectionTarget::Session, vec![preset("gpt-5.4")]);
    let add_index = view.entry_count() - 1;

    assert_eq!(view.data.entry_at(add_index), Some(EntryKind::AddDirectProvider));
    view.select_item(add_index);

    match &view.mode {
        ViewMode::AddDirectProvider(form) => {
            assert_eq!(form.wire_api(), WireApi::Chat);
            assert_eq!(form.selected_row(), 0);
            assert!(!form.is_submitting());
        }
        other => panic!("unexpected mode: {other:?}"),
    }
}

#[test]
fn direct_provider_endpoint_inline_validation_blocks_empty_name_and_url() {
    let (tx, rx) = mpsc::channel::<AppEvent>();
    let mut view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: vec![preset("gpt-5.4")],
            current_model: "gpt-5.4".to_string(),
            current_model_provider_id: Some("openai".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: None,
            current_context_window: Some(1_047_576),
            current_auto_compact_token_limit: Some(942_818),
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: Vec::new(),
            target: ModelSelectionTarget::Session,
        },
        AppEventSender::new(tx),
    );
    view.open_direct_provider_form();

    assert!(view.submit_direct_provider_form());
    let ViewMode::AddDirectProvider(form) = &view.mode else {
        panic!("expected endpoint form");
    };
    assert_eq!(form.error(), Some("Display name is required."));
    assert!(rx.try_recv().is_err());
}

#[test]
fn direct_provider_endpoint_no_key_submission_emits_normalized_request() {
    let (tx, rx) = mpsc::channel::<AppEvent>();
    let mut view = ModelSelectionView::new(
        ModelSelectionViewParams {
            presets: vec![preset("gpt-5.4")],
            current_model: "gpt-5.4".to_string(),
            current_model_provider_id: Some("openai".to_owned()),
            current_effort: ReasoningEffort::Medium,
            current_service_tier: None,
            current_context_mode: None,
            current_context_window: Some(1_047_576),
            current_auto_compact_token_limit: Some(942_818),
            compaction_order: code_core::config::CompactionOrder::default(),
            use_chat_model: false,
            direct_provider_catalogs: Vec::new(),
            target: ModelSelectionTarget::Session,
        },
        AppEventSender::new(tx),
    );
    view.open_direct_provider_form();
    let ViewMode::AddDirectProvider(form) = &mut view.mode else {
        panic!("expected endpoint form");
    };
    form.display_name_field_mut().set_text("Local Ollama");
    form.base_url_field_mut().set_text("http://127.0.0.1:11434/v1/");

    assert!(view.submit_direct_provider_form());

    match rx.recv().expect("add provider event") {
        AppEvent::AddDirectModelProvider(Redacted(request)) => {
            assert_eq!(request.display_name, "Local Ollama");
            assert_eq!(request.base_url, "http://127.0.0.1:11434/v1");
            assert_eq!(request.api_key, None);
            assert_eq!(request.wire_api, WireApi::Chat);
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[test]
fn direct_provider_endpoint_escape_discards_secret_text() {
    let mut view = make_view(ModelSelectionTarget::Session, vec![preset("gpt-5.4")]);
    view.open_direct_provider_form();
    let ViewMode::AddDirectProvider(form) = &mut view.mode else {
        panic!("expected endpoint form");
    };
    form.api_key_field_mut().set_text("secret-that-must-be-dropped");

    assert!(view.handle_key_event_direct(KeyEvent::from(KeyCode::Esc)));
    assert!(matches!(view.mode, ViewMode::Main));
    assert!(!format!("{:?}", view.mode).contains("secret-that-must-be-dropped"));
}

#[test]
fn direct_provider_endpoint_failure_stays_inline_and_success_returns_to_models() {
    let mut view = make_view(ModelSelectionTarget::Session, vec![preset("gpt-5.4")]);
    view.open_direct_provider_form();

    view.finish_direct_provider_add(Err("Authentication failed.".to_owned()));
    let ViewMode::AddDirectProvider(form) = &view.mode else {
        panic!("expected endpoint form after failure");
    };
    assert_eq!(form.error(), Some("Authentication failed."));
    assert!(!form.is_submitting());

    view.finish_direct_provider_add(Ok(()));
    assert!(matches!(view.mode, ViewMode::Main));
}

#[test]
fn compaction_order_setting_is_selectable_and_sends_a_persistence_request() {
    let (tx, rx) = mpsc::channel::<AppEvent>();
    let mut view = make_view(ModelSelectionTarget::Session, Vec::new());
    view.app_event_tx = AppEventSender::new(tx);
    let index = view.data.compaction_order_entry_index().unwrap();
    assert_eq!(view.data.entry_at(index), Some(EntryKind::CompactionOrder));
    view.select_item(index);
    assert!(matches!(rx.try_recv().unwrap(), AppEvent::PersistCompactionOrder {
        order: code_core::config::CompactionOrder::LocalFirst,
    }));
}

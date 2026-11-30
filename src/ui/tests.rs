use super::*;
use i_slint_backend_testing::ElementHandle;

fn flush() {
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(20));
    slint::platform::update_timers_and_animations();
}

fn button(ui: &MainWindow, label: &str) -> Result<ElementHandle> {
    let mut matches: Vec<_> = ElementHandle::find_by_accessible_label(ui, label)
        .filter(|element| {
            element.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button)
        })
        .collect();
    ensure!(
        matches.len() == 1,
        "Expected one accessible {label:?} control, got {}",
        matches.len()
    );
    matches.pop().context("The accessible control disappeared")
}

fn activate(ui: &MainWindow, label: &str) -> Result<()> {
    button(ui, label)?.invoke_accessible_default_action();
    flush();
    Ok(())
}

fn compact_button(ui: &MainWindow, label: &str, panel: &ElementHandle) -> Result<ElementHandle> {
    let element = button(ui, label)?;
    let size = element.size();
    let position = element.absolute_position();
    let bounds = panel.size();
    let origin = panel.absolute_position();
    ensure!(
        (44.0..=46.0).contains(&size.height) && size.width >= 44.0,
        "{label} is not a compact touch target: {size:?}"
    );
    ensure!(
        position.x >= origin.x
            && position.y >= origin.y
            && position.x + size.width <= origin.x + bounds.width + 1.0
            && position.y + size.height <= origin.y + bounds.height + 1.0,
        "{label} does not fit: {position:?} {size:?} within {origin:?} {bounds:?}"
    );
    Ok(element)
}

fn fixture() -> Result<MainWindow> {
    i_slint_backend_testing::init_no_event_loop();
    let ui = MainWindow::new()?;
    ui.window().set_size(slint::LogicalSize::new(1200.0, 900.0));
    ui.show()?;
    ui.set_can_manage(true);
    ui.set_games(rows(
        model::GAMES
            .iter()
            .map(|&game| widgets::GameCard {
                title: model::title(game).into(),
                subtitle: model::subtitle(game).into(),
                installed: false,
                status: "Example".into(),
            })
            .collect(),
    ));
    Ok(ui)
}

#[test]
fn connection_indicator_is_centered_with_header_controls_at_every_window_width() -> Result<()> {
    let ui = fixture()?;
    for width in [720.0, 900.0, 1200.0] {
        ui.window().set_size(slint::LogicalSize::new(width, 900.0));
        for (text, connected, connecting) in [
            ("Offline", false, false),
            ("Reconnecting…", false, true),
            ("Connected · LENOVO-GO", true, false),
            ("Connected · A longer paired computer name", true, false),
        ] {
            ui.set_connection(text.into());
            ui.set_connected(connected);
            ui.set_connecting(connecting);
            flush();
            let status = ElementHandle::find_by_accessible_label(&ui, text)
                .next()
                .context("Missing header connection indicator")?;
            let about = button(&ui, "About")?;
            let position = status.absolute_position();
            let size = status.size();
            let center = position.y + size.height / 2.0;
            let about_center = about.absolute_position().y + about.size().height / 2.0;
            ensure!(
                (center - about_center).abs() <= 1.0,
                "Connection indicator is not centered at {width}px ({text}): {center} vs {about_center}"
            );
            ensure!(
                position.x >= 0.0
                    && position.x + size.width < about.absolute_position().x
                    && about.absolute_position().x + about.size().width <= width,
                "Connection indicator overlaps the header controls at {width}px ({text})"
            );
        }
    }
    Ok(())
}

#[test]
fn nx2apple_comparison_shows_each_branchs_game_details_and_unknown_format_warnings() -> Result<()> {
    let ui = fixture()?;
    ui.set_section(2);
    ui.set_nx2apple_paired(true);
    ui.set_nx2apple_available(true);
    ui.set_nx2apple_local("File/container timestamp: 2026-11-29T21:00:00Z".into());
    ui.set_nx2apple_cloud("File/container timestamp: 2026-11-28T21:00:00Z".into());
    let known = widgets::SaveCard {
        title: "Slot 1".into(),
        kind: "Manual save".into(),
        date: "2026-11-17 01:20 · game clock".into(),
        hearts: "12".into(),
        rupees: "888".into(),
        played: "40h 42m".into(),
        extra: "Location MainField".into(),
        warning: "".into(),
    };
    let unknown = widgets::SaveCard {
        title: "Slot 2".into(),
        kind: "Save slot".into(),
        date: "Save date unavailable".into(),
        hearts: "Unavailable".into(),
        rupees: "Unavailable".into(),
        played: "Unavailable".into(),
        extra: "4 files".into(),
        warning: "Save details unavailable: unsupported save format".into(),
    };
    ui.set_nx2apple_local_saves(rows(vec![known]));
    ui.set_nx2apple_cloud_saves(rows(vec![unknown]));
    let scroll = ElementHandle::find_by_element_id(&ui, "MainWindow::main-scroll")
        .next()
        .context("Missing NX comparison scroll view")?;
    for game in [nx2apple::Game::Longshot, nx2apple::Game::Totk] {
        ui.set_nx2apple_game_name(game.name().into());
        ui.set_nx2apple_totk(game == nx2apple::Game::Totk);
        for width in [720.0, 900.0, 1200.0] {
            ui.window().set_size(slint::LogicalSize::new(width, 900.0));
            for label in [
                format!("{} · Slot 1", game.name()),
                "2026-11-17 01:20 · game clock".into(),
                "40h 42m".into(),
                "NX2Apple · Slot 2".into(),
                "Save details unavailable: unsupported save format".into(),
            ] {
                scroll.scroll(0.0, 5000.0);
                flush();
                let mut visible = None;
                for _ in 0..30 {
                    if let Some(element) =
                        ElementHandle::find_by_accessible_label(&ui, &label).next()
                    {
                        visible = Some(element);
                        break;
                    }
                    scroll.scroll(0.0, -150.0);
                    flush();
                }
                let element =
                    visible.with_context(|| format!("Missing NX comparison detail {label:?}"))?;
                let position = element.absolute_position();
                ensure!(
                    position.x >= 0.0 && position.x + element.size().width <= width,
                    "NX comparison detail {label:?} overflows at {width}px"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn nx2apple_device_asks_only_for_icloud_folder_and_routes_sync_and_conflict_choices() -> Result<()>
{
    fn reveal(ui: &MainWindow, label: &str) -> Result<()> {
        let scroll = ElementHandle::find_by_element_id(ui, "MainWindow::main-scroll")
            .next()
            .context("Missing device-page scroll view")?;
        scroll.scroll(0.0, 5000.0);
        flush();
        for _ in 0..30 {
            if let Some(control) =
                ElementHandle::find_by_accessible_label(ui, label).find(|element| {
                    element.accessible_role()
                        == Some(i_slint_backend_testing::AccessibleRole::Button)
                        || element.accessible_role()
                            == Some(i_slint_backend_testing::AccessibleRole::Checkbox)
                })
            {
                scroll.scroll(
                    0.0,
                    scroll.absolute_position().y + scroll.size().height / 2.0
                        - control.absolute_position().y
                        - control.size().height / 2.0,
                );
                flush();
                return Ok(());
            }
            scroll.scroll(0.0, -150.0);
            flush();
        }
        bail!("Cannot scroll to NX2Apple control {label:?}")
    }

    let ui = fixture()?;
    for game in [nx2apple::Game::Longshot, nx2apple::Game::Totk] {
        ui.set_section(2);
        ui.set_nx2apple_paired(false);
        ui.set_nx2apple_folder("".into());
        ui.set_nx2apple_direction(0);
        ui.set_nx2apple_game_name(game.name().into());
        ui.set_nx2apple_totk(game == nx2apple::Game::Totk);
        ui.set_nx2apple_available(true);
        let actions = Rc::new(RefCell::new(Vec::new()));
        let recorded = actions.clone();
        ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
        let toggles = Rc::new(RefCell::new(Vec::new()));
        let recorded = toggles.clone();
        ui.on_toggle(move |toggle, value| recorded.borrow_mut().push((toggle, value)));
        flush();
        reveal(&ui, "Choose iCloud folder")?;
        ui.set_nx2apple_available(false);
        flush();
        button(&ui, "Choose iCloud folder")?.invoke_accessible_default_action();
        flush();
        assert!(actions.borrow().is_empty());
        ui.set_nx2apple_available(true);
        for label in [
            "Pair NX2Apple".to_owned(),
            "Set up NX2Apple directories".to_owned(),
            format!("Choose {} game folder", game.name()),
            format!(
                "Choose {} {} folder",
                game.name(),
                if game == nx2apple::Game::Longshot {
                    "user"
                } else {
                    "profile"
                }
            ),
            "Choose NX2Apple backup folder".to_owned(),
        ] {
            assert!(
                ElementHandle::find_by_accessible_label(&ui, &label)
                    .next()
                    .is_none()
            );
        }
        for width in [720.0, 900.0, 1200.0] {
            ui.window().set_size(slint::LogicalSize::new(width, 900.0));
            flush();
            let label = "Choose iCloud folder";
            reveal(&ui, label)?;
            let control = button(&ui, label)?;
            let position = control.absolute_position();
            let size = control.size();
            ensure!(
                size.height >= 44.0
                    && position.x >= 0.0
                    && position.x + size.width <= width + 1.0
                    && position.y >= 0.0
                    && position.y + size.height <= 900.0,
                "{label} does not fit at {width}px"
            );
            activate(&ui, label)?;
            assert_eq!(
                actions.borrow_mut().pop(),
                Some((Action::ChooseNx2appleFolder, 0))
            );
        }
        ui.set_nx2apple_folder(r"C:\iCloud\NX2Apple\A long example game directory".into());
        ui.set_nx2apple_paired(true);
        ui.set_nx2apple_auto_export(true);
        reveal(&ui, "Auto-send PC saves")?;
        let automatic = ElementHandle::find_by_accessible_label(&ui, "Auto-send PC saves")
            .find(|element| {
                element.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Checkbox)
            })
            .context("Missing automatic PC sending control")?;
        automatic.invoke_accessible_default_action();
        flush();
        assert_eq!(
            toggles.borrow_mut().pop(),
            Some((Toggle::Nx2appleAutoExport, false))
        );
        reveal(&ui, "Change iCloud folder")?;
        activate(&ui, "Change iCloud folder")?;
        assert_eq!(
            actions.borrow_mut().pop(),
            Some((Action::ChooseNx2appleFolder, 0))
        );
        reveal(&ui, "Sync now")?;
        activate(&ui, "Sync now")?;
        assert_eq!(actions.borrow_mut().pop(), Some((Action::Nx2appleCheck, 0)));
        ui.set_nx2apple_local_saves(rows(
            (1..=6)
                .map(|slot| widgets::SaveCard {
                    title: format!("Slot {slot}").into(),
                    kind: "Synthetic save".into(),
                    date: "Game save date".into(),
                    hearts: "4".into(),
                    rupees: "10".into(),
                    played: "2h".into(),
                    extra: "Synthetic details".into(),
                    warning: "".into(),
                })
                .collect(),
        ));
        ui.set_nx2apple_direction(3);
        flush();
        let first_choice = button(&ui, &format!("Use {} save", game.name()))?;
        ensure!(
            first_choice.absolute_position().y + first_choice.size().height <= 900.0,
            "The required first-sync choice was hidden below the comparison cards"
        );
        for (label, index) in [
            (format!("Use {} save", game.name()), 0),
            ("Use NX2Apple save".into(), 1),
        ] {
            reveal(&ui, &label)?;
            activate(&ui, &label)?;
            assert_eq!(
                actions.borrow_mut().pop(),
                Some((Action::Nx2appleSync, index))
            );
        }
        ui.set_nx2apple_available(false);
        flush();
        button(&ui, "Use NX2Apple save")?.invoke_accessible_default_action();
        flush();
        assert!(
            actions.borrow().is_empty(),
            "A busy NX2Apple device accepted a replacement"
        );
        ui.set_nx2apple_direction(0);
        ui.set_nx2apple_available(true);
        reveal(&ui, "Disconnect NX2Apple")?;
        activate(&ui, "Disconnect NX2Apple")?;
        assert_eq!(toggles.borrow_mut().pop(), Some((Toggle::Nx2apple, false)));
        for (label, index) in [("Longshot saves", 0), ("TotK Recomp saves", 1)] {
            reveal(&ui, label)?;
            activate(&ui, label)?;
            assert_eq!(
                actions.borrow_mut().pop(),
                Some((Action::SelectNx2appleGame, index))
            );
        }
    }
    Ok(())
}

#[test]
fn totk_source_fsr_support_routes_opt_in_and_license_review_and_blocks_busy_controls() -> Result<()>
{
    let ui = fixture()?;
    ui.set_selected_game(1);
    ui.set_section(1);
    flush();
    ui.set_source_mode(true);
    ui.set_setup_step(2);
    let toggles = Rc::new(RefCell::new(Vec::new()));
    let recorded = toggles.clone();
    ui.on_toggle(move |toggle, value| recorded.borrow_mut().push((toggle, value)));
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    flush();
    let scroll = ElementHandle::find_by_element_id(&ui, "MainWindow::main-scroll")
        .next()
        .context("Missing TotK source-build scroll view")?;
    scroll.scroll(0.0, -400.0);
    flush();
    let fsr = ElementHandle::find_by_accessible_label(&ui, "AMD FSR 4 / 4.1 support")
        .find(|element| {
            element.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Checkbox)
        })
        .context("Missing TotK source-build AMD FSR opt-in")?;
    fsr.invoke_accessible_default_action();
    flush();
    assert_eq!(toggles.borrow_mut().pop(), Some((Toggle::Fsr, true)));
    activate(&ui, "Review AMD SDK terms")?;
    assert_eq!(actions.borrow_mut().pop(), Some((Action::AmdTerms, 0)));
    ui.set_can_manage(false);
    flush();
    fsr.invoke_accessible_default_action();
    flush();
    assert!(toggles.borrow().is_empty());
    ui.set_source_mode(false);
    flush();
    assert!(
        !ElementHandle::find_by_accessible_label(&ui, "AMD FSR 4 / 4.1 support")
            .any(|element| element.accessible_role()
                == Some(i_slint_backend_testing::AccessibleRole::Checkbox))
    );
    Ok(())
}

#[test]
fn totk_dlss_support_is_available_for_official_and_source_setup_and_routes_consent() -> Result<()> {
    let ui = fixture()?;
    ui.set_selected_game(1);
    ui.set_section(1);
    let toggles = Rc::new(RefCell::new(Vec::new()));
    let recorded = toggles.clone();
    ui.on_toggle(move |toggle, value| recorded.borrow_mut().push((toggle, value)));
    for source in [false, true] {
        ui.set_source_mode(source);
        ui.set_setup_step(2);
        flush();
        let mut matches = ElementHandle::find_by_accessible_label(
            &ui,
            "NVIDIA DLSS / DLAA support",
        )
        .filter(|element| {
            element.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Checkbox)
        });
        let toggle = matches
            .next()
            .context("TotK DLSS opt-in must be visible for both setup paths")?;
        assert!(matches.next().is_none());
        toggle.invoke_accessible_default_action();
        flush();
        assert_eq!(toggles.borrow().last(), Some(&(Toggle::Nvidia, true)));
        button(&ui, "Review NVIDIA SDK terms")?;
    }
    ui.set_can_manage(false);
    flush();
    let count = toggles.borrow().len();
    ElementHandle::find_by_accessible_label(&ui, "NVIDIA DLSS / DLAA support")
        .find(|element| {
            element.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Checkbox)
        })
        .context("Missing disabled TotK DLSS control")?
        .invoke_accessible_default_action();
    flush();
    assert_eq!(toggles.borrow().len(), count);
    Ok(())
}

#[test]
fn oot_project_controls_fit_beside_play_and_select_the_project_in_setup() -> Result<()> {
    let ui = fixture()?;
    ui.set_selected_game(2);
    ui.set_installed(true);
    ui.set_can_play(true);
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    for width in [720.0, 900.0, 1200.0] {
        ui.window().set_size(slint::LogicalSize::new(width, 1200.0));
        for section in [0, 1] {
            ui.set_section(section);
            flush();
            assert!(
                !ElementHandle::find_by_accessible_label(&ui, "Triforce")
                    .any(|element| element.accessible_role()
                        == Some(i_slint_backend_testing::AccessibleRole::Button))
            );
            let element = button(&ui, "Longshot")?;
            let position = element.absolute_position();
            let size = element.size();
            ensure!(
                position.x >= 0.0 && position.x + size.width <= width + 1.0,
                "Longshot overflows at {width}px: {position:?} {size:?}"
            );
            ensure!(
                size.height >= 44.0,
                "OOT project selector lost its touch target"
            );
            if section == 0 {
                let selector = button(&ui, "Longshot")?;
                ensure!(
                    ElementHandle::find_by_accessible_label(&ui, "Play").any(|play| {
                        let distance = play.absolute_position().y - selector.absolute_position().y;
                        distance > 0.0 && distance <= 70.0
                    }),
                    "OOT project selection is not adjacent to Play"
                );
            }
            activate(&ui, "Longshot")?;
            assert_eq!(
                actions.borrow_mut().pop(),
                Some((Action::SelectOotProject, 1))
            );
            ui.set_longshot(true);
            ui.set_needs_longshot(true);
            flush();
            activate(&ui, "Switch to Longshot")?;
            assert_eq!(
                actions.borrow_mut().pop(),
                Some((Action::SelectOotProject, 1))
            );
            ui.set_needs_longshot(false);
        }
    }
    Ok(())
}

#[test]
fn source_progress_and_live_activity_fit_handhelds_and_keep_actions_in_app() -> Result<()> {
    let ui = fixture()?;
    ui.set_section(1);
    ui.set_source_busy(true);
    ui.set_source_building(true);
    ui.set_operation_busy(true);
    ui.set_source_progress_visible(true);
    ui.set_source_message("Preparing shaders for Ocarina of Time".into());
    ui.set_source_elapsed("1h 12m 34s".into());
    ui.set_source_eta("About 23m 45s".into());
    ui.set_source_work("360 / 500 modules (72.0% of stage work)".into());
    ui.set_source_log(r"C:\Build logs\oot.log".into());
    ui.set_source_activity("Compiling code_009.c\nPreparing shaders".into());
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    for dark in [false, true] {
        ui.set_dark_mode(dark);
        for width in [720.0, 900.0, 1200.0] {
            ui.window().set_size(slint::LogicalSize::new(width, 1800.0));
            for known in [false, true] {
                ui.set_source_progress_known(known);
                ui.set_source_progress(0.72);
                ui.set_show_source_activity(false);
                flush();
                assert!(
                    ElementHandle::find_by_accessible_label(&ui, "Open full log externally")
                        .next()
                        .is_none()
                );
                activate(&ui, "Show live activity")?;
                assert!(ui.get_show_source_activity());
                assert!(
                    actions.borrow().is_empty(),
                    "Live activity launched an external log viewer"
                );
                for label in [
                    "Hide live activity",
                    "Cancel safely",
                    "Open full log externally",
                ] {
                    let element = button(&ui, label)?;
                    let position = element.absolute_position();
                    let size = element.size();
                    ensure!(
                        position.x >= 0.0 && position.x + size.width <= width + 1.0,
                        "{label} overflows at {width}px: {position:?} {size:?}"
                    );
                    ensure!(
                        size.height >= 44.0,
                        "Build controls lost their touch target"
                    );
                }
                activate(&ui, "Hide live activity")?;
            }
        }
    }
    ui.window().set_size(slint::LogicalSize::new(720.0, 720.0));
    flush();
    let cancel = button(&ui, "Cancel safely")?;
    ensure!(
        cancel.absolute_position().y + cancel.size().height <= 720.0,
        "Cancel is offscreen on a handheld"
    );
    activate(&ui, "Cancel safely")?;
    assert_eq!(&*actions.borrow(), &[(Action::CancelSource, 0)]);
    actions.borrow_mut().clear();
    ui.set_source_busy(false);
    ui.set_source_building(false);
    ui.set_operation_busy(false);
    ui.set_has_built(true);
    ui.set_source_message("Build completed".into());
    flush();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Cancel safely")
            .next()
            .is_none()
    );
    activate(&ui, "Use completed build")?;
    assert_eq!(&*actions.borrow(), &[(Action::UseBuilt, 0)]);
    Ok(())
}

#[test]
fn live_build_activity_wraps_long_lines_and_scrolls_to_the_last_line_on_handhelds() -> Result<()> {
    let ui = fixture()?;
    ui.set_section(1);
    ui.set_source_building(true);
    ui.set_operation_busy(true);
    ui.set_show_source_activity(true);
    let folder = r"C:\Builds\";
    let nested = r"long-library-folder\".repeat(40);
    let activity = (0..6)
        .map(|index| format!(r"Compiling {folder}{nested}module_{index}.cpp"))
        .collect::<Vec<_>>()
        .join("\n");
    ui.set_source_activity(activity.into());
    for width in [720.0, 900.0] {
        ui.window().set_size(slint::LogicalSize::new(width, 720.0));
        flush();
        let scroll = ElementHandle::find_by_element_id(&ui, "MainWindow::activity-scroll")
            .next()
            .context("Missing live activity scroll view")?;
        let text = ElementHandle::find_by_element_id(&ui, "MainWindow::activity-text")
            .next()
            .context("Missing live activity output")?;
        ensure!(
            text.size().width > 0.0 && text.size().width <= scroll.size().width,
            "Long log lines overflowed the scroll view at {width}px"
        );
        ensure!(
            text.size().height > scroll.size().height,
            "Wrapped activity was clipped instead of growing the scrollable content at {width}px"
        );
        scroll.scroll(0.0, -5000.0);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
        flush();
        let top = scroll.absolute_position().y;
        let bottom = text.absolute_position().y + text.size().height;
        ensure!(
            text.absolute_position().y < top
                && (top..=top + scroll.size().height + 1.0).contains(&bottom),
            "Cannot scroll to the end of the wrapped log at {width}px"
        );
    }
    Ok(())
}

#[test]
fn build_settings_stay_locked_while_navigation_and_completion_actions_work() -> Result<()> {
    let ui = fixture()?;
    ui.window().set_size(slint::LogicalSize::new(900.0, 2000.0));
    ui.set_section(1);
    ui.set_selected_game(2);
    flush();
    ui.set_setup_step(2);
    ui.set_source_mode(true);
    ui.set_source_tag("v1.0.0-test".into());
    ui.set_source_message("Compiling Ocarina of Time".into());
    ui.set_source_busy(true);
    ui.set_source_building(true);
    ui.set_operation_busy(true);
    ui.set_source_ready(true);
    ui.set_can_manage(false);
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    let toggles = Rc::new(RefCell::new(Vec::new()));
    let recorded = toggles.clone();
    ui.on_toggle(move |toggle, value| recorded.borrow_mut().push((toggle, value)));
    flush();
    activate(&ui, "Build & install")?;
    activate(&ui, "Build from source")?;
    let approval = ElementHandle::find_by_accessible_label(
        &ui,
        "I reviewed the source and approve this build",
    )
    .next()
    .context("Missing locked build approval")?;
    approval.invoke_accessible_default_action();
    assert!(actions.borrow().is_empty());
    assert!(toggles.borrow().is_empty());
    activate(&ui, "Devices")?;
    assert_eq!(ui.get_section(), 2);
    activate(&ui, "Game setup")?;
    assert_eq!(ui.get_section(), 1);
    ui.set_source_busy(false);
    ui.set_source_building(false);
    ui.set_operation_busy(false);
    ui.set_can_manage(true);
    ui.set_build_result_game(2);
    ui.set_source_message("Build verified and selected".into());
    ui.set_build_result_title("Ocarina of Time".into());
    ui.set_build_complete(true);
    flush();
    for dark in [false, true] {
        ui.set_dark_mode(dark);
        for width in [720.0, 900.0, 1200.0] {
            ui.window().set_size(slint::LogicalSize::new(width, 720.0));
            flush();
            ensure!(
                ElementHandle::find_by_accessible_label(&ui, "Build complete")
                    .next()
                    .is_some(),
                "Build completion is not visible"
            );
            let notice = ElementHandle::find_by_element_id(&ui, "MainWindow::build-notice")
                .next()
                .context("Missing build notice")?;
            ensure!(
                notice.size().height <= 60.0 && notice.absolute_position().y < 100.0,
                "The completion notice takes up too much of the viewport"
            );
            compact_button(&ui, "Go to Play", &notice)?;
            compact_button(&ui, "Dismiss", &notice)?;
        }
    }
    activate(&ui, "Go to Play")?;
    assert_eq!(ui.get_section(), 0);
    assert!(
        actions.borrow().is_empty(),
        "Completion started a game without a play reservation"
    );
    activate(&ui, "View build")?;
    assert_eq!(ui.get_section(), 1);
    ui.set_selected_game(1);
    flush();
    activate(&ui, "View build")?;
    assert_eq!(ui.get_section(), 1);
    assert_eq!(ui.get_selected_game(), 2);
    activate(&ui, "Dismiss")?;
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Build complete")
            .next()
            .is_none()
    );
    ui.set_build_needs_activation(true);
    flush();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Build ready — activation required")
            .next()
            .is_some()
    );
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Build complete")
            .next()
            .is_none()
    );
    activate(&ui, "View build")?;
    assert_eq!(ui.get_section(), 1);
    Ok(())
}

#[test]
fn desktop_shortcut_settings_route_repair_and_disable_duplicate_requests() -> Result<()> {
    let ui = fixture()?;
    ui.set_section(5);
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    flush();
    activate(&ui, "Create / repair desktop shortcut")?;
    assert_eq!(&*actions.borrow(), &[(Action::CreateDesktopShortcut, 0)]);
    ui.set_desktop_shortcut_busy(true);
    flush();
    activate(&ui, "Repairing desktop shortcut…")?;
    assert_eq!(actions.borrow().len(), 1);
    ui.set_desktop_shortcut_busy(false);
    ui.set_demo_mode(true);
    flush();
    activate(&ui, "Create / repair desktop shortcut")?;
    assert_eq!(
        actions.borrow().len(),
        1,
        "Preview mode created a real desktop link"
    );
    Ok(())
}

#[test]
fn game_file_setup_routes_each_games_inputs_and_clear_actions() -> Result<()> {
    let ui = fixture()?;
    ui.window()
        .set_size(slint::LogicalSize::new(1200.0, 2600.0));
    ui.set_section(1);
    ui.set_selected_game(1);
    ui.set_source_input(r"C:\Games\base.nsp".into());
    ui.set_source_update(r"C:\Games\update.nsp".into());
    ui.set_source_keys(r"C:\Games\prod.keys".into());
    let choices = Rc::new(RefCell::new(Vec::new()));
    let recorded = choices.clone();
    ui.on_choose_input(move |kind| recorded.borrow_mut().push(kind));
    let clears = Rc::new(RefCell::new(Vec::new()));
    let recorded = clears.clone();
    ui.on_clear_input(move |kind| recorded.borrow_mut().push(kind));
    flush();
    for label in [
        "Choose TotK base game (.nsp)",
        "Choose TotK update (.nsp)",
        "Choose prod.keys",
    ] {
        activate(&ui, label)?;
    }
    activate(&ui, "Optional firmware fonts")?;
    activate(&ui, "Choose font folder")?;
    for label in ["Clear game input", "Clear update", "Clear keys selection"] {
        activate(&ui, label)?;
    }
    assert_eq!(&*choices.borrow(), &[0, 1, 2, 3]);
    assert_eq!(&*clears.borrow(), &[0, 1, 2]);
    ui.set_selected_game(2);
    ui.set_source_mode(true);
    flush();
    ui.set_setup_step(1);
    ui.set_source_input(r"C:\Games\Ocarina of Time.nup".into());
    flush();
    assert!(!ui.get_extra_game_inputs());
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Choose prod.keys")
            .next()
            .is_none()
    );
    activate(&ui, "Choose OOT game (.nup)")?;
    activate(&ui, "Use extracted OOT game files")?;
    activate(&ui, "Choose extracted OOT folder")?;
    activate(&ui, "Clear game input")?;
    assert_eq!(&choices.borrow()[4..], &[0, 4]);
    assert_eq!(&clears.borrow()[3..], &[0]);
    ui.set_can_manage(false);
    flush();
    activate(&ui, "Choose OOT game (.nup)")?;
    assert_eq!(choices.borrow().len(), 6);
    Ok(())
}

#[test]
fn texture_library_routes_install_switch_and_restore_actions() -> Result<()> {
    let ui = fixture()?;
    ui.window()
        .set_size(slint::LogicalSize::new(1200.0, 2600.0));
    ui.set_section(4);
    ui.set_texture_creators(rows(vec![
        widgets::TextureCreator {
            name: "First pack".into(),
            version: "Imported today".into(),
            ..Default::default()
        },
        widgets::TextureCreator {
            name: "Second pack".into(),
            version: "1.2.0".into(),
            has_site: true,
            ..Default::default()
        },
    ]));
    ui.set_packs(rows(vec![
        widgets::PackCard {
            title: "Current pack".into(),
            active: true,
            ..Default::default()
        },
        widgets::PackCard {
            title: "Previous pack".into(),
            ..Default::default()
        },
    ]));
    ui.set_can_import_textures(true);
    ui.set_can_change_textures(true);
    ui.set_textures_active(true);
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    let toggles = Rc::new(RefCell::new(Vec::new()));
    let recorded = toggles.clone();
    ui.on_toggle(move |toggle, value| recorded.borrow_mut().push((toggle, value)));
    flush();
    activate(&ui, "Activate")?;
    activate(&ui, "Disable pack and restore original textures")?;
    activate(&ui, "Install ZIP")?;
    assert_eq!(
        &*actions.borrow(),
        &[(Action::ActivateTexture, 1), (Action::DisableTextures, 0)]
    );
    activate(&ui, "First pack · Change")?;
    activate(&ui, "Second pack")?;
    assert_eq!(ui.get_texture_creator(), 1);
    assert_eq!(ui.get_texture_version(), "1.2.0");
    assert!(!ui.get_texture_picker_open());
    assert!(toggles.borrow().contains(&(Toggle::TextureConsent, false)));
    ui.set_texture_consent(true);
    flush();
    activate(&ui, "Visit creator download page")?;
    activate(&ui, "Install ZIP")?;
    activate(&ui, "Install folder")?;
    assert_eq!(
        &actions.borrow()[2..],
        &[
            (Action::OpenTextureSite, 1),
            (Action::ImportTextureZip, 0),
            (Action::ImportTextureFolder, 0),
        ]
    );
    ui.set_texture_recovery(true);
    ui.set_texture_busy(true);
    ui.set_texture_cancellable(true);
    flush();
    activate(&ui, "Cancel installation safely")?;
    assert_eq!(actions.borrow().last(), Some(&(Action::CancelTextures, 0)));
    Ok(())
}

#[test]
fn legacy_textures_are_visible_and_cataloguing_requires_consent_and_idle_state() -> Result<()> {
    let ui = fixture()?;
    ui.window()
        .set_size(slint::LogicalSize::new(1200.0, 3000.0));
    ui.set_section(4);
    ui.set_textures_unmanaged(true);
    ui.set_can_import_textures(true);
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    flush();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Existing textures detected")
            .next()
            .is_some()
    );
    assert!(
        ElementHandle::find_by_accessible_label(
            &ui,
            "No packs installed yet. Choose a pack and install its ZIP or folder below."
        )
        .next()
        .is_none()
    );
    activate(&ui, "Add existing textures to library")?;
    assert!(actions.borrow().is_empty());
    ui.set_texture_consent(true);
    activate(&ui, "Add existing textures to library")?;
    assert_eq!(&*actions.borrow(), &[(Action::ImportExistingTextures, 0)]);
    ui.set_can_import_textures(false);
    activate(&ui, "Add existing textures to library")?;
    assert_eq!(actions.borrow().len(), 1);
    ui.set_textures_unmanaged(false);
    flush();
    assert!(button(&ui, "Add existing textures to library").is_err());
    Ok(())
}

#[test]
fn build_page_scroll_survives_navigation_and_progress_refreshes() -> Result<()> {
    let ui = fixture()?;
    ui.window().set_size(slint::LogicalSize::new(900.0, 720.0));
    ui.set_section(1);
    ui.set_source_building(true);
    ui.set_source_busy(true);
    ui.set_operation_busy(true);
    ui.set_source_progress_visible(true);
    ui.set_show_source_activity(true);
    ui.set_source_activity("Compiling source\nPreparing shaders".into());
    flush();
    let scroll = ElementHandle::find_by_element_type_name(&ui, "ScrollView")
        .next()
        .context("Missing main scroll view")?;
    scroll.scroll(0.0, -250.0);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    flush();
    let before = ui.get_scroll_position();
    assert!(before < -20.0, "The build page did not scroll");
    for progress in [0.2, 0.3, 0.4] {
        ui.set_source_progress(progress);
        ui.set_source_elapsed(format!("{} seconds", progress * 100.0).into());
        ui.set_source_activity(format!("Compiling module {}", progress * 100.0).into());
        flush();
        assert!((ui.get_scroll_position() - before).abs() <= 1.0);
    }
    ui.invoke_navigate(1);
    flush();
    assert!((ui.get_scroll_position() - before).abs() <= 1.0);
    ui.invoke_navigate(5);
    flush();
    ui.invoke_navigate(1);
    flush();
    assert!(
        (ui.get_scroll_position() - before).abs() <= 1.0,
        "Returning to the running build lost its scroll position: {before} -> {}",
        ui.get_scroll_position()
    );
    Ok(())
}

#[test]
fn source_diff_is_available_in_tools_and_build_review_without_approving_a_build() -> Result<()> {
    let ui = fixture()?;
    ui.window()
        .set_size(slint::LogicalSize::new(1200.0, 1800.0));
    ui.set_section(1);
    ui.set_source_mode(true);
    ui.set_source_tag("v1.2.0".into());
    ui.set_source_commit("b".repeat(40).into());
    ui.set_source_comparison("Newer release available.".into());
    ui.set_can_compare_source(true);
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    for step in [0, 2] {
        ui.set_setup_step(step);
        flush();
        activate(&ui, "Compare with installed source")?;
        assert!(!ui.get_source_consent());
    }
    assert_eq!(
        &*actions.borrow(),
        &[(Action::CompareSource, 0), (Action::CompareSource, 0)]
    );
    ui.set_can_compare_source(false);
    flush();
    assert!(button(&ui, "Compare with installed source").is_err());
    Ok(())
}

#[test]
fn themed_confirmation_blocks_background_actions_and_delivers_the_choice() -> Result<()> {
    let ui = fixture()?;
    let answers = Rc::new(RefCell::new(Vec::new()));
    let recorded = answers.clone();
    let weak = ui.as_weak();
    ui.on_confirmation_response(move |answer| {
        recorded.borrow_mut().push(answer);
        if let Some(ui) = weak.upgrade() {
            ui.set_confirmation_open(false);
        }
    });
    ui.set_confirmation_title("Update Twilight Sync".into());
    ui.set_confirmation_message("Twilight Sync will restart.".into());
    ui.set_confirmation_open(true);
    flush();
    activate(&ui, "About")?;
    assert!(!ui.get_about_open());
    activate(&ui, "Cancel")?;
    assert!(!ui.get_confirmation_open());
    ui.set_confirmation_open(true);
    flush();
    activate(&ui, "Continue")?;
    assert_eq!(&*answers.borrow(), &[false, true]);
    Ok(())
}

#[test]
fn slint_navigation_game_selection_and_build_gates_route_real_component_actions() -> Result<()> {
    let ui = fixture()?;
    let selections = Rc::new(RefCell::new(Vec::new()));
    let selected = selections.clone();
    ui.on_game_selected(move |game| selected.borrow_mut().push(game));
    activate(&ui, "Select Ocarina of Time")?;
    assert_eq!(ui.get_selected_game(), 2);
    assert_eq!(&*selections.borrow(), &[2]);
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    activate(&ui, "Game setup")?;
    assert_eq!(ui.get_section(), 1);
    ui.set_source_mode(true);
    ui.set_source_ready(false);
    activate(&ui, "Check source & tools")?;
    assert_eq!(actions.borrow().last(), Some(&(Action::CheckSource, 0)));
    actions.borrow_mut().clear();
    activate(&ui, "3  Build")?;
    assert_eq!(ui.get_setup_step(), 2);
    let scroll = ElementHandle::find_by_element_type_name(&ui, "ScrollView")
        .next()
        .context("Missing main scroll view")?;
    scroll.scroll(0.0, -1800.0);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    activate(&ui, "Build & install")?;
    assert!(
        actions.borrow().is_empty(),
        "A disabled source control executed an action"
    );
    ui.set_source_ready(true);
    activate(&ui, "Build & install")?;
    assert_eq!(actions.borrow().last(), Some(&(Action::BuildSource, 0)));
    for (label, section) in [
        ("Devices", 2),
        ("Save history", 3),
        ("Textures", 4),
        ("Settings", 5),
    ] {
        activate(&ui, label)?;
        assert_eq!(ui.get_section(), section);
    }
    activate(&ui, "About")?;
    assert!(ui.get_about_open());
    activate(&ui, "View third-party licenses")?;
    assert_eq!(actions.borrow().last(), Some(&(Action::OpenLicenses, 0)));
    activate(&ui, "Devices")?;
    assert_eq!(ui.get_section(), 5);
    activate(&ui, "Done")?;
    assert!(!ui.get_about_open());
    Ok(())
}

#[test]
fn about_dialog_stays_compact_and_keeps_project_links_in_view() -> Result<()> {
    let ui = fixture()?;
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.set_build_profile("Release".into());
    ui.set_build_target("windows / x86_64".into());
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    for (dark, width, height) in [(false, 720.0, 600.0), (true, 1200.0, 900.0)] {
        ui.set_dark_mode(dark);
        ui.window().set_size(slint::LogicalSize::new(width, height));
        activate(&ui, "About")?;
        let dialog = ElementHandle::find_by_element_id(&ui, "MainWindow::about-dialog")
            .next()
            .context("Missing About dialog")?;
        let size = dialog.size();
        ensure!(
            size.width <= 500.0 && size.height <= 350.0,
            "The About dialog is too large at {width} × {height}: {size:?}"
        );
        for label in [
            "Done",
            "Developer",
            "Source code",
            "Releases",
            "View third-party licenses",
        ] {
            let control = compact_button(&ui, label, &dialog)?;
            ensure!(
                control.size().width < size.width / 2.0,
                "{label} is stretching across the About dialog"
            );
        }
        activate(&ui, "Done")?;
        assert!(!ui.get_about_open());
    }

    activate(&ui, "About")?;
    for label in [
        "Developer",
        "Source code",
        "Releases",
        "View third-party licenses",
    ] {
        activate(&ui, label)?;
    }
    assert_eq!(
        &*actions.borrow(),
        &[
            (Action::ProjectLink, 0),
            (Action::ProjectLink, 1),
            (Action::ProjectLink, 2),
            (Action::OpenLicenses, 0),
        ]
    );
    Ok(())
}

#[test]
fn both_setup_methods_link_to_the_single_transfer_permissions_hub() -> Result<()> {
    let ui = fixture()?;
    ui.window()
        .set_size(slint::LogicalSize::new(1200.0, 3000.0));
    ui.set_section(1);
    ui.set_can_offer_game_file(true);
    ui.set_can_offer_update(true);
    ui.set_can_offer_keys(true);
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    for (game, source) in [(2, true), (1, false), (1, true)] {
        ui.set_section(1);
        ui.set_selected_game(game);
        ui.set_source_mode(source);
        flush();
        assert!(button(&ui, "Offer prod.keys").is_err());
        assert!(button(&ui, "Offer OOT .nup").is_err());
        assert!(button(&ui, "Offer TotK base .nsp").is_err());
        assert!(
            ElementHandle::find_by_accessible_label(
                &ui,
                "I own this game and allow game-file transfers"
            )
            .next()
            .is_none()
        );
        activate(&ui, "Open game-file transfers")?;
        assert_eq!(ui.get_section(), 5);
        assert_eq!(ui.get_selected_game(), game);
        if game == 2 {
            activate(&ui, "Offer OOT .nup")?;
            assert_eq!(actions.borrow().last(), Some(&(Action::OfferGameFile, 0)));
        } else {
            for (label, index) in [
                ("Offer TotK base .nsp", 0),
                ("Offer TotK update .nsp", 1),
                ("Offer prod.keys", 2),
            ] {
                activate(&ui, label)?;
                assert_eq!(
                    actions.borrow().last(),
                    Some(&(Action::OfferGameFile, index))
                );
            }
        }
    }
    ui.set_pending_iso(true);
    ui.set_can_accept_iso(true);
    for section in 0..6 {
        ui.set_section(section);
        flush();
        activate(&ui, "Choose destination & receive")?;
        assert_eq!(actions.borrow().last(), Some(&(Action::AcceptIso, 0)));
        activate(&ui, "Decline file")?;
        assert_eq!(actions.borrow().last(), Some(&(Action::DeclineIso, 0)));
    }
    Ok(())
}

#[test]
fn settings_transfer_hub_reuses_selected_inputs_and_routes_only_manual_offers() -> Result<()> {
    let ui = fixture()?;
    ui.window()
        .set_size(slint::LogicalSize::new(1200.0, 3600.0));
    ui.set_section(5);
    ui.set_can_send_iso(true);
    ui.set_can_offer_game_file(true);
    ui.set_can_offer_update(true);
    ui.set_can_offer_keys(true);
    ui.set_source_input(r"C:\Games\base.nsp".into());
    ui.set_source_update(r"C:\Games\update.nsp".into());
    let keys = r"C:\Games\prod.keys";
    ui.set_source_keys(keys.into());
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    let choices = Rc::new(RefCell::new(Vec::new()));
    let recorded = choices.clone();
    ui.on_choose_input(move |kind| recorded.borrow_mut().push(kind));
    let games = Rc::new(RefCell::new(Vec::new()));
    let recorded = games.clone();
    ui.on_game_selected(move |game| recorded.borrow_mut().push(game));
    flush();
    activate(&ui, "Choose ISO / RVZ")?;
    activate(&ui, "Offer verified disc")?;
    assert_eq!(
        &*actions.borrow(),
        &[(Action::ChooseIso, 0), (Action::SendIso, 0)]
    );
    activate(&ui, "TotK")?;
    assert_eq!(ui.get_selected_game(), 1);
    assert!(
        ElementHandle::find_by_accessible_label(&ui, keys)
            .next()
            .is_some(),
        "The transfer hub did not reuse the selected build key"
    );
    assert_eq!(actions.borrow().len(), 2, "Selecting a game offered a file");
    for (choose, offer, index) in [
        ("Choose game file", "Offer TotK base .nsp", 0),
        ("Choose update file", "Offer TotK update .nsp", 1),
        ("Choose key file", "Offer prod.keys", 2),
    ] {
        activate(&ui, choose)?;
        assert_eq!(choices.borrow().last(), Some(&index));
        activate(&ui, offer)?;
        assert_eq!(
            actions.borrow().last(),
            Some(&(Action::OfferGameFile, index))
        );
    }
    activate(&ui, "OOT")?;
    assert_eq!(ui.get_selected_game(), 2);
    assert!(button(&ui, "Offer prod.keys").is_err());
    activate(&ui, "Offer OOT .nup")?;
    assert_eq!(actions.borrow().last(), Some(&(Action::OfferGameFile, 0)));
    assert_eq!(&*games.borrow(), &[1, 2]);
    ui.set_can_manage(false);
    ui.set_can_offer_game_file(false);
    flush();
    let offered = actions.borrow().len();
    activate(&ui, "Choose game file")?;
    activate(&ui, "Offer OOT .nup")?;
    assert_eq!(actions.borrow().len(), offered);
    assert_eq!(&*choices.borrow(), &[0, 1, 2]);
    ui.window().set_size(slint::LogicalSize::new(720.0, 720.0));
    ui.set_section(0);
    ui.set_selected_game(0);
    ui.set_section(5);
    flush();
    let scroll = ElementHandle::find_by_element_type_name(&ui, "ScrollView")
        .next()
        .context("Missing settings scroll view")?;
    for _ in 0..20 {
        if button(&ui, "TotK").is_ok() {
            break;
        }
        scroll.scroll(0.0, -150.0);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
        flush();
    }
    let before = button(&ui, "TotK")?.absolute_position().y;
    activate(&ui, "TotK")?;
    let after = button(&ui, "TotK")?.absolute_position().y;
    ensure!(
        (before - after).abs() <= 1.0,
        "Changing transfer game jumped away from the controls"
    );
    Ok(())
}

#[test]
fn compared_saves_show_verified_details_and_metadata_warnings() -> Result<()> {
    let ui = fixture()?;
    let detail = "Verified example inventory detail";
    let warning = "Unsupported example save metadata";
    ui.set_remote_saves(rows(vec![widgets::SaveCard {
        title: "Other PC".into(),
        extra: detail.into(),
        warning: warning.into(),
        ..Default::default()
    }]));
    flush();
    let scroll = ElementHandle::find_by_element_type_name(&ui, "ScrollView")
        .next()
        .context("Missing main scroll view")?;
    scroll.scroll(0.0, -4000.0);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    flush();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, warning)
            .next()
            .is_some()
    );
    activate(&ui, "Save details")?;
    assert!(
        ElementHandle::find_by_element_type_name(&ui, "Muted").any(|element| element
            .accessible_label()
            .is_some_and(|label| label.contains(detail)))
    );
    Ok(())
}

#[test]
fn settings_cards_expand_with_their_content_instead_of_overlapping() -> Result<()> {
    let ui = fixture()?;
    ui.window()
        .set_size(slint::LogicalSize::new(1200.0, 1400.0));
    ui.set_section(5);
    flush();
    let toggle =
        ElementHandle::find_by_accessible_label(&ui, "Automatically check for app updates")
            .find(|element| {
                element.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Checkbox)
            })
            .context("Missing update preference")?;
    let next = ElementHandle::find_by_accessible_label(&ui, "Keep the good things coming")
        .next()
        .context("Missing update section")?;
    ensure!(
        next.absolute_position().y >= toggle.absolute_position().y + toggle.size().height,
        "The next settings card overlaps its predecessor"
    );
    Ok(())
}

#[test]
fn source_wizard_next_preserves_scroll_and_clamps_shorter_steps() -> Result<()> {
    let ui = fixture()?;
    ui.set_section(1);
    ui.set_source_mode(true);
    ui.set_tools(rows(
        ["C++ build tools", ".NET SDK", "MSYS2"]
            .into_iter()
            .map(|name| widgets::ToolRow {
                name: name.into(),
                detail: "Synthetic prerequisite, never executed".into(),
                ready: true,
                ..Default::default()
            })
            .collect(),
    ));
    let scroll = ElementHandle::find_by_element_id(&ui, "MainWindow::main-scroll")
        .next()
        .context("Missing main scroll view")?;
    for width in [720.0, 900.0, 1200.0] {
        ui.window().set_size(slint::LogicalSize::new(width, 720.0));
        for game in [0, 1, 2] {
            ui.set_selected_game(game);
            ui.set_setup_step(0);
            flush();
            let steps: &[(&str, i32)] = if game == 0 {
                &[("Next: review build", 2)]
            } else {
                &[("Next: game files", 1), ("Next: review build", 2)]
            };
            for &(label, step) in steps {
                scroll.scroll(0.0, -4000.0);
                i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
                flush();
                let before = ui.get_scroll_position();
                assert!(before < -20.0, "The source wizard did not scroll");
                let next = button(&ui, label)?;
                let top = scroll.absolute_position().y;
                assert!(
                    next.absolute_position().y >= top
                        && next.absolute_position().y + next.size().height
                            <= top + scroll.size().height + 1.0,
                    "{label} is not visible at {width}px for game {game}"
                );
                next.mock_single_click(slint::platform::PointerEventButton::Left);
                flush();
                assert_eq!(ui.get_setup_step(), step);
                let after = ui.get_scroll_position();
                scroll.scroll(0.0, -4000.0);
                i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
                flush();
                let end = ui.get_scroll_position();
                assert!(
                    (after - before.max(end)).abs() <= 1.0,
                    "{label} lost the scroll position at {width}px for game {game}: {before} -> {after}, end {end}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn source_wizard_reaches_review_without_a_dead_end_for_every_game() -> Result<()> {
    let ui = fixture()?;
    activate(&ui, "Game setup")?;
    ui.set_source_mode(true);
    for game in [1, 2] {
        ui.set_selected_game(game);
        flush();
        activate(&ui, "2  Game files")?;
        let scroll = ElementHandle::find_by_element_type_name(&ui, "ScrollView")
            .next()
            .context("Missing main scroll view")?;
        scroll.scroll(0.0, -4000.0);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
        flush();
        activate(&ui, "Next: review build")?;
        assert_eq!(ui.get_setup_step(), 2);
    }
    ui.set_selected_game(0);
    flush();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "2  Game files")
            .next()
            .is_none()
    );
    activate(&ui, "2  Build")?;
    assert_eq!(ui.get_setup_step(), 2);
    Ok(())
}

#[test]
fn source_cancellation_remains_available_after_leaving_the_build_step() -> Result<()> {
    let ui = fixture()?;
    ui.set_section(1);
    ui.set_source_mode(true);
    ui.set_source_busy(true);
    ui.set_operation_busy(true);
    ui.set_can_manage(false);
    ui.set_selected_game(2);
    flush();
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    activate(&ui, "Cancel safely")?;
    assert_eq!(&*actions.borrow(), &[(Action::CancelSource, 0)]);
    Ok(())
}

#[test]
fn dependency_rows_preserve_controls_details_and_actions_as_setup_completes() -> Result<()> {
    let ui = fixture()?;
    ui.window()
        .set_size(slint::LogicalSize::new(1200.0, 3200.0));
    ui.set_section(1);
    ui.set_selected_game(1);
    ui.set_source_mode(true);
    flush();
    ui.set_setup_step(0);
    let tools: Vec<_> = [
        ("Visual Studio 2026 C++ tools and Windows SDK 26100", 3),
        (".NET SDK 10", 1),
        ("MSYS2 UCRT64 compiler/runtime development packages", 2),
    ]
    .into_iter()
    .map(|(name, setup)| widgets::ToolRow {
        name: name.into(),
        detail: format!(
            r"Missing C:\a very long SDK installation directory\{}\include\required.h",
            "toolchain".repeat(12)
        )
        .into(),
        setup,
        ..Default::default()
    })
    .collect();
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    let controls = |label: &str| {
        let mut elements: Vec<_> = ElementHandle::find_by_accessible_label(&ui, label)
            .filter(|element| {
                element.accessible_role() == Some(i_slint_backend_testing::AccessibleRole::Button)
            })
            .collect();
        elements.sort_by(|left, right| {
            left.absolute_position()
                .y
                .total_cmp(&right.absolute_position().y)
        });
        elements
    };
    for dark in [false, true] {
        ui.set_dark_mode(dark);
        for width in [720.0, 900.0, 1200.0] {
            ui.window().set_size(slint::LogicalSize::new(width, 3200.0));
            replace_rows(ui.get_tools(), tools.clone(), |model| ui.set_tools(model));
            ui.set_tools_missing(true);
            ui.set_can_manage(true);
            flush();
            let setup_buttons = controls("Set up");
            let command_buttons = controls("Commands");
            assert_eq!(setup_buttons.len(), 3);
            assert_eq!(command_buttons.len(), 3);
            for (index, expected) in [
                Action::SetupVisualStudio,
                Action::SetupDotnet,
                Action::SetupMsys,
            ]
            .into_iter()
            .enumerate()
            {
                setup_buttons[index].invoke_accessible_default_action();
                assert_eq!(actions.borrow().last(), Some(&(expected, 0)));
            }
            for (index, expected) in [
                Action::CopyVisualStudio,
                Action::CopyDotnet,
                Action::CopyMsys,
            ]
            .into_iter()
            .enumerate()
            {
                command_buttons[index].invoke_accessible_default_action();
                assert_eq!(actions.borrow().last(), Some(&(expected, 0)));
            }
            controls("Details")[0].invoke_accessible_default_action();
            flush();
            let mut installing = tools.clone();
            installing[0].busy = true;
            replace_rows(ui.get_tools(), installing, |model| ui.set_tools(model));
            ui.set_can_manage(false);
            flush();
            assert_eq!(
                controls("Hide details").len(),
                1,
                "A row refresh discarded its expansion"
            );
            let previous_actions = actions.borrow().len();
            controls("Set up")[0].invoke_accessible_default_action();
            assert_eq!(
                actions.borrow().len(),
                previous_actions,
                "Setup can start twice"
            );
            let installed: Vec<_> = tools
                .iter()
                .cloned()
                .map(|mut tool| {
                    tool.ready = true;
                    tool.detail = "".into();
                    tool
                })
                .collect();
            replace_rows(ui.get_tools(), installed, |model| ui.set_tools(model));
            ui.set_tools_missing(false);
            ui.set_can_manage(true);
            flush();
            assert!(
                ui.get_show_tool_details(),
                "Completing setup collapsed the checks"
            );
            assert_eq!(controls("Installed").len(), 3);
            assert_eq!(controls("Commands").len(), 3);
            assert_eq!(controls("Hide details").len(), 1);
            for label in ["Installed", "Commands", "Hide details"] {
                for element in controls(label) {
                    let position = element.absolute_position();
                    let size = element.size();
                    ensure!(
                        position.x >= 0.0 && position.x + size.width <= width + 1.0,
                        "{label} overflows at {width}px: {position:?} {size:?}"
                    );
                    ensure!(
                        size.height >= 44.0,
                        "Dependency control lost its touch target"
                    );
                }
            }
            controls("Installed")[0].invoke_accessible_default_action();
            assert_eq!(actions.borrow().len(), previous_actions);
            controls("Hide details")[0].invoke_accessible_default_action();
            flush();
        }
    }
    ui.window().set_size(slint::LogicalSize::new(720.0, 720.0));
    ui.set_sdk_busy(true);
    ui.set_source_busy(true);
    ui.set_operation_busy(true);
    ui.set_source_message(
        "Setting up the SDK. Complete Microsoft's installer and Windows approval prompts.".into(),
    );
    flush();
    let status = ElementHandle::find_by_accessible_label(&ui, "Installing build prerequisites")
        .next()
        .context("Installer status is offscreen on a handheld")?;
    assert!(status.absolute_position().y + status.size().height <= 720.0);
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Cancel safely")
            .next()
            .is_none()
    );
    Ok(())
}

#[test]
fn visible_navigation_controls_fit_handheld_and_desktop_layouts_in_both_themes() -> Result<()> {
    let ui = fixture()?;
    for dark in [false, true] {
        ui.set_dark_mode(dark);
        for width in [720.0_f32, 900.0, 1200.0] {
            ui.window().set_size(slint::LogicalSize::new(width, 720.0));
            flush();
            for label in [
                "Play",
                "Game setup",
                "Devices",
                "Save history",
                "Textures",
                "Settings",
                "About",
            ] {
                let element = button(&ui, label)?;
                let position = element.absolute_position();
                let size = element.size();
                ensure!(
                    position.x >= -1.0 && position.x + size.width <= width + 1.0,
                    "{label} overflows at {width}px: {position:?} {size:?}"
                );
                ensure!(
                    size.height >= 44.0,
                    "{label} is smaller than the required touch target"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn comparison_requires_an_explicit_verified_branch_and_resets_stale_choices() -> Result<()> {
    let ui = fixture()?;
    ui.set_has_conflict(true);
    ui.set_local_revision("a".repeat(64).into());
    ui.set_remote_revision("b".repeat(64).into());
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    activate(&ui, "Compare saves")?;
    assert!(ui.get_comparison_open());
    assert_eq!(ui.get_branch_choice(), -1);
    activate(&ui, "Game setup")?;
    assert_eq!(ui.get_section(), 0, "A modal allowed background navigation");
    activate(&ui, "Select other PC's branch")?;
    activate(&ui, "Choose a branch above")?;
    assert_eq!(&*actions.borrow(), &[(Action::Compare, 0)]);
    ui.set_can_resolve(true);
    activate(&ui, "Select other PC's branch")?;
    assert_eq!(ui.get_branch_choice(), 1);
    activate(&ui, "Use other PC's save")?;
    assert_eq!(actions.borrow().last(), Some(&(Action::UseRemote, 0)));
    ui.set_remote_revision("c".repeat(64).into());
    flush();
    assert_eq!(ui.get_branch_choice(), -1);
    activate(&ui, "Choose a branch above")?;
    assert_eq!(actions.borrow().len(), 2);
    activate(&ui, "Not now")?;
    assert!(!ui.get_comparison_open());
    Ok(())
}

#[test]
fn restored_appearance_reconnect_and_cross_game_decisions_are_actionable() -> Result<()> {
    let ui = fixture()?;
    let appearances = Rc::new(RefCell::new(Vec::new()));
    let recorded = appearances.clone();
    ui.on_appearance_selected(move |mode| recorded.borrow_mut().push(mode));
    ui.set_section(5);
    flush();
    for label in ["System", "Light", "Dark"] {
        activate(&ui, label)?;
    }
    assert_eq!(
        &*appearances.borrow(),
        &[
            widgets::AppearanceMode::System,
            widgets::AppearanceMode::Light,
            widgets::AppearanceMode::Dark
        ]
    );
    let actions = Rc::new(RefCell::new(Vec::new()));
    let recorded = actions.clone();
    ui.on_action(move |action, index| recorded.borrow_mut().push((action, index)));
    ui.set_attention(rows(vec![widgets::AttentionCard {
        game_index: 2,
        title: "Ocarina of Time".into(),
        detail: "Incoming save".into(),
    }]));
    flush();
    activate(&ui, "Review decision")?;
    assert_eq!(actions.borrow().last(), Some(&(Action::ViewGame, 2)));
    ui.set_attention(rows(Vec::new()));
    ui.set_section(2);
    ui.set_peer_key("b".repeat(64).into());
    ui.set_can_reconnect(false);
    flush();
    let count = actions.borrow().len();
    activate(&ui, "Reconnect")?;
    assert_eq!(actions.borrow().len(), count);
    ui.set_can_reconnect(true);
    activate(&ui, "Reconnect")?;
    assert_eq!(actions.borrow().last(), Some(&(Action::Reconnect, 0)));
    activate(&ui, "Verified device identity")?;
    assert!(
        ElementHandle::find_by_accessible_label(&ui, &"b".repeat(64))
            .next()
            .is_some()
    );
    Ok(())
}

#[test]
fn active_pairing_prioritizes_the_code_and_both_approvals_in_a_short_window() -> Result<()> {
    let ui = fixture()?;
    ui.window().set_size(slint::LogicalSize::new(720.0, 600.0));
    ui.set_section(2);
    ui.set_pairing_code("1234 5678".into());
    ui.set_remote_approved(true);
    flush();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "1234 5678")
            .next()
            .is_some()
    );
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "This PC · waiting")
            .next()
            .is_some()
    );
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Other PC · approved")
            .next()
            .is_some()
    );
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Open pairing")
            .next()
            .is_none()
    );
    let approve = button(&ui, "Codes match")?;
    ensure!(
        approve.absolute_position().y + approve.size().height <= 600.0,
        "Pairing approval requires scrolling past discovery instead of focusing the code"
    );
    Ok(())
}

#[test]
fn history_preview_preserves_save_dates_details_and_validation_warnings() -> Result<()> {
    let ui = fixture()?;
    ui.set_section(3);
    ui.set_history(rows(vec![widgets::HistoryCard {
        id: "snapshot-id".into(),
        title: "Preserved save".into(),
        metadata: "Parent: verified-parent\nPartner branch: verified-peer-parent".into(),
        ..Default::default()
    }]));
    ui.set_preview_id("snapshot-id".into());
    ui.set_preview_title("Read-only progress".into());
    ui.set_preview_saves(rows(vec![widgets::SaveCard {
        title: "Preview slot".into(),
        date: "2026-10-25 14:15 UTC".into(),
        extra: "Horse: Epona".into(),
        warning: "Unsupported optional metadata; no invented progress".into(),
        ..Default::default()
    }]));
    flush();
    let scroll = ElementHandle::find_by_element_type_name(&ui, "ScrollView")
        .next()
        .context("Missing main scroll view")?;
    scroll.scroll(0.0, -4000.0);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(300));
    flush();
    for label in [
        "2026-10-25 14:15 UTC",
        "Horse: Epona",
        "Unsupported optional metadata; no invented progress",
    ] {
        ensure!(
            ElementHandle::find_by_accessible_label(&ui, label)
                .next()
                .is_some(),
            "History preview lost {label}"
        );
    }
    Ok(())
}

#[test]
fn feature_pages_and_comparison_keep_touch_controls_inside_handheld_bounds() -> Result<()> {
    let ui = fixture()?;
    ui.set_source_mode(true);
    ui.set_selected_game(2);
    ui.set_advanced_source(true);
    ui.set_pending_save(true);
    ui.set_has_conflict(true);
    ui.set_comparison_reason(
        "Wait for both verified snapshots and finish this game's active session.".into(),
    );
    let save = widgets::SaveCard {
        title: "Slot 1 · Example player with a long name".into(),
        hearts: "Unavailable".into(),
        rupees: "Unavailable".into(),
        played: "Unavailable".into(),
        ..Default::default()
    };
    ui.set_local_saves(rows(vec![save.clone()]));
    ui.set_remote_saves(rows(vec![save]));
    ui.set_texture_creators(rows(vec![widgets::TextureCreator {
        name: "Authorized custom texture import".into(),
        description: "Synthetic creator description".into(),
        ..Default::default()
    }]));
    ui.set_history(rows(vec![widgets::HistoryCard {
        title: "Snapshot #12".into(),
        ..Default::default()
    }]));
    for dark in [false, true] {
        ui.set_dark_mode(dark);
        for width in [720.0_f32, 900.0, 1200.0] {
            ui.window().set_size(slint::LogicalSize::new(width, 720.0));
            for section in 0..6 {
                ui.set_section(section);
                for step in if section == 1 { 0..3 } else { 0..1 } {
                    ui.set_setup_step(step);
                    flush();
                    for element in ElementHandle::find_by_element_type_name(&ui, "ActionButton") {
                        let position = element.absolute_position();
                        let size = element.size();
                        ensure!(
                            position.x >= -1.0 && position.x + size.width <= width + 1.0,
                            "{:?} overflows section {section}, step {step}, {width}px: {position:?} {size:?}",
                            element.accessible_label()
                        );
                        ensure!(
                            size.height >= 44.0,
                            "A feature control lost its touch target"
                        );
                    }
                }
            }
            ui.set_section(0);
            ui.set_has_conflict(true);
            ui.set_comparison_open(true);
            flush();
            for label in ["Choose a branch above", "Not now"] {
                let element = button(&ui, label)?;
                let position = element.absolute_position();
                let size = element.size();
                ensure!(
                    position.x >= 0.0
                        && position.x + size.width <= width
                        && position.y >= 0.0
                        && position.y + size.height <= 720.0,
                    "Comparison footer left the viewport at {width}px: {label}"
                );
            }
            ui.set_comparison_open(false);
        }
    }
    Ok(())
}

use super::{App, Controller, NameKind, PickerColor, Reply, is_key_text, post, shell, theme};
use slint::ComponentHandle;
use std::{cell::RefCell, path::Path, rc::Rc, time::Duration};

pub(super) fn register_navigation_and_settings(ui: &App, controller: &Rc<RefCell<Controller>>) {
    {
        let c = controller.clone();
        ui.on_navigate(move |p, path| c.borrow_mut().typed_path(p as usize, path.to_string()));
    }
    {
        let c = controller.clone();
        ui.on_command(move |p, command| c.borrow_mut().command(p as usize, command));
    }
    {
        let c = controller.clone();
        ui.on_sort(move |p, column| c.borrow_mut().sort(p as usize, column as usize));
    }
    {
        let c = controller.clone();
        ui.on_crumb(move |p, i| c.borrow_mut().crumb(p as usize, i as usize));
    }
    {
        let c = controller.clone();
        ui.on_place(move |i| c.borrow_mut().place(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_home(move || c.borrow_mut().home());
    }
    {
        let c = controller.clone();
        ui.on_bookmark_open(move |i| c.borrow_mut().open_bookmark(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_drive_open(move |i| {
            let mut controller = c.borrow_mut();
            if let Some(root) = controller
                .drives
                .get(i as usize)
                .map(|drive| drive.root.clone())
            {
                let pane = controller.active;
                controller.open_drive(pane, root);
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_bookmark_add(move || c.borrow_mut().add_bookmark());
    }
    {
        let c = controller.clone();
        // After the menu popup has closed: closing it takes the focus back from the dialog.
        ui.on_bookmark_edit(move |i| {
            let c = c.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                c.borrow_mut().edit_bookmark(i as usize)
            });
        });
    }
    {
        let c = controller.clone();
        ui.on_bookmark_edited(move |i, path, text| {
            c.borrow_mut().bookmark_edited(i as usize, path, &text)
        });
    }
    {
        let c = controller.clone();
        ui.on_bookmark_browse(move |i| c.borrow_mut().bookmark_browse(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_bookmark_delete(move |i| c.borrow_mut().delete_bookmark(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_bookmark_move(move |i, down, follow| {
            c.borrow_mut().move_bookmark(i as usize, down, follow)
        });
    }
    {
        let c = controller.clone();
        ui.on_bookmark_add_current(move || c.borrow_mut().bookmark_add_current());
    }
    {
        let c = controller.clone();
        ui.on_bookmark_done(move |save| c.borrow_mut().bookmark_done(save));
    }
    {
        let c = controller.clone();
        ui.on_open_settings(move || c.borrow_mut().open_settings());
    }
    ui.on_alt_tapped(shell::take_alt_tap);
    {
        let c = controller.clone();
        ui.on_menu_shown(move || {
            if let Ok(c) = c.try_borrow() {
                c.apply_opacity();
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_setting_edited(move |i, text| c.borrow_mut().setting_edited(i as usize, &text));
    }
    {
        let c = controller.clone();
        ui.on_setting_reset(move |i| c.borrow_mut().setting_reset(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_setting_browse(move |i| c.borrow_mut().setting_browse(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_settings_done(move |save| c.borrow_mut().settings_done(save));
    }
    {
        let c = controller.clone();
        ui.on_layout_committed(move || c.borrow_mut().layout_committed());
    }
    {
        let c = controller.clone();
        ui.on_agent_folder_add(move || c.borrow_mut().agent_folder_add());
    }
    {
        let c = controller.clone();
        ui.on_agent_folder_remove(move |i| c.borrow_mut().agent_folder_remove(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_agent_memory_open(move || c.borrow().agent_memory_open());
    }
    {
        let c = controller.clone();
        ui.on_memory_answer(move |code| c.borrow_mut().memory_answer(code));
    }
    {
        let c = controller.clone();
        ui.on_agent_show(move || c.borrow_mut().open_agent());
    }
    {
        let c = controller.clone();
        ui.on_agent_send(move |text| c.borrow_mut().agent_send(&text));
    }
    {
        let c = controller.clone();
        ui.on_agent_cancel(move || c.borrow_mut().agent_cancel());
    }
    {
        let c = controller.clone();
        ui.on_agent_recall(move |older, current| {
            c.borrow_mut().agent_recall(older, &current).into()
        });
    }
    {
        let c = controller.clone();
        ui.on_agent_new(move || c.borrow_mut().agent_new());
    }
    {
        let c = controller.clone();
        ui.on_agent_copy(move || c.borrow().agent_copy());
    }
    {
        let c = controller.clone();
        ui.on_agent_close(move || c.borrow_mut().close_agent());
    }
}

pub(super) fn register_appearance(ui: &App, controller: &Rc<RefCell<Controller>>) {
    {
        let c = controller.clone();
        ui.on_color_base(move |i, color| c.borrow_mut().color_base(i as usize, color));
    }
    {
        let c = controller.clone();
        ui.on_color_ext(move |i, exts, color| {
            c.borrow_mut().color_ext(i as usize, exts.as_str(), color)
        });
    }
    {
        let c = controller.clone();
        ui.on_color_ext_delete(move |i| c.borrow_mut().color_ext_delete(i as usize));
    }
    {
        let c = controller.clone();
        ui.on_colors_reset(move || c.borrow_mut().colors_reset());
    }
    {
        let c = controller.clone();
        ui.on_font_set(move |family, size| c.borrow_mut().font_set(family.as_str(), size as f32));
    }
    ui.on_read_color(|text| {
        theme::parse(&text).map_or_else(PickerColor::default, |color| {
            let hsv = color.to_hsva();
            theme::picker_color(color, hsv.hue, hsv.saturation, hsv.value)
        })
    });
    ui.on_make_color(|h, s, v| theme::picker_color(slint::Color::from_hsva(h, s, v, 1.0), h, s, v));
    controller.borrow().apply_appearance();
    {
        let c = controller.clone();
        ui.on_font_filter(move |query, selected| c.borrow().font_filter(&query, &selected));
    }
    ui.on_font_search_text(|text| is_key_text(&text));
}

pub(super) fn register_file_actions(ui: &App, controller: &Rc<RefCell<Controller>>) {
    {
        let c = controller.clone();
        ui.on_name_validate(move |name| c.borrow().name_error(&name).into());
    }
    {
        let c = controller.clone();
        ui.on_name_done(move |ok, name| c.borrow_mut().name_done(ok, name.to_string()));
    }
    {
        let c = controller.clone();
        ui.on_menu_command(move |command| {
            let mut c = c.borrow_mut();
            let p = c.active;
            match command {
                0 => c.open_name(p, NameKind::NewFile),
                1 => c.open_name(p, NameKind::NewFolder),
                2 => c.toggle_hidden(p),
                3 => c.copy(p, false),
                4 => c.paste(p),
                5 => c.delete(p, false),
                6 => c.copy_text(p, false),
                7 => c.copy_text(p, true),
                8 => c.select_same_extension(p),
                9 => c.toggle_attributes(),
                20..=24 => c.toggle_column(command as usize - 20),
                10 => c.set_layout(2, false),
                11 => c.set_layout(3, false),
                12 => c.set_layout(4, false),
                13 => c.set_layout(3, true),
                30 => c.open_find(p, 1),
                31 => c.find_next(p, true),
                32 => c.open_find(p, 2),
                34 => c.open_find(p, 3),
                40 => c.toggle_compare(),
                46 => c.toggle_duplicates(p),
                41 => c.open_terminal(p),
                42 => c.properties(p),
                43 => c.open_explorer(p),
                44 => c.windows_properties(p),
                // Virtual, so Explorer shows it.
                45 => {
                    std::thread::spawn(|| {
                        post(Reply::Opened(shell::explore(Path::new(
                            "shell:RecycleBinFolder",
                        ))))
                    });
                }
                _ => {}
            }
        });
    }
    {
        let c = controller.clone();
        ui.on_find_edited(move |text| c.borrow_mut().find_edited(&text));
    }
    {
        let c = controller.clone();
        ui.on_find_done(move |ok, text| c.borrow_mut().find_done(ok, &text));
    }
    {
        let c = controller.clone();
        ui.on_find_next(move |forward| c.borrow_mut().find_next_typing(forward));
    }
    {
        let c = controller.clone();
        ui.on_page_resized(move |p, size| {
            c.borrow_mut()
                .page_resized(p as usize, size.max(1) as usize)
        });
    }
    {
        let c = controller.clone();
        ui.on_page_step(move |p, forward, ctrl| {
            c.borrow_mut().page_step(p as usize, forward, ctrl)
        });
    }
    {
        let c = controller.clone();
        ui.on_copy_path(move |p| c.borrow_mut().copy_path(p as usize));
    }
    {
        let c = controller.clone();
        ui.on_blank_menu(move |p, extended| c.borrow_mut().blank_menu(p as usize, extended));
    }
}

pub(super) fn register_input_and_close(ui: &App, controller: &Rc<RefCell<Controller>>) {
    {
        let c = controller.clone();
        ui.on_pointer(move |p, index, ctrl, shift, kind| {
            c.borrow_mut()
                .pointer(p as usize, index as usize, ctrl, shift, kind)
        });
    }
    {
        let c = controller.clone();
        ui.on_key_event(move |p, event| c.borrow_mut().key(p as usize, event));
    }
    {
        let c = controller.clone();
        ui.on_blank(move |p| {
            let mut c = c.borrow_mut();
            c.active(p as usize);
            c.panes[p as usize].model.selection.borrow_mut().clear();
            c.repaint(p as usize);
        });
    }
    {
        let c = controller.clone();
        ui.on_props_close(move || c.borrow_mut().close_props());
    }
    {
        let c = controller.clone();
        ui.on_props_copy(move || c.borrow_mut().props_copy());
    }
    {
        let c = controller.clone();
        ui.on_props_copy_path(move || c.borrow().props_copy_path());
    }
    {
        let c = controller.clone();
        ui.on_props_hash_key(move |force| c.borrow_mut().props_hash_key(force));
    }
    {
        let c = controller.clone();
        ui.on_props_windows(move || c.borrow_mut().props_windows());
    }
    {
        let c = controller.clone();
        ui.on_ask_answer(move |code, name, all| c.borrow_mut().answer(code, name.to_string(), all));
    }
    {
        let c = controller.clone();
        ui.on_ask_validate(move |name| c.borrow().validate(&name).into());
    }
    {
        let c = controller.clone();
        ui.window().on_close_requested(move || {
            let Ok(mut c) = c.try_borrow_mut() else {
                return slint::CloseRequestResponse::KeepWindowShown;
            };
            if c.operations != 0 || super::dnd::is_dragging() {
                c.message("ファイル操作が完了してからウィンドウを閉じてください");
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            // A hash in progress stops reading the file.
            c.close_props();
            c.remember_window();
            if let Err(e) = c.save_config() {
                c.fail(format!("設定を保存できません: {e}"));
            }
            let _ = slint::quit_event_loop();
            slint::CloseRequestResponse::HideWindow
        });
    }
}

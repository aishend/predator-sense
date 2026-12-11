//! Audio page: DTS:X Ultra (predator-audio). Talks to the `predator-audio` command, never blocking the UI.

use crate::widgets::*;
use adw::prelude::*;
use gtk::gio;
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

/// Acer's sound modes as `predator-audio mode` names them, with what each is for.
const SOUNDS: [(&str, &str, &str); 8] = [
    ("music", "Music", "Wider stereo and fuller bass."),
    ("movie", "Movie", "Surround effect and clearer dialogue."),
    ("voice", "Voice", "Speech up front: calls and podcasts."),
    ("game1", "Game: FPS", "Footsteps and positions stand out."),
    ("game2", "Game: RTS", "A wide, even sound stage."),
    ("game3", "Game: RPG", "Immersive, with deeper effects."),
    ("custom", "Custom", "Acer's custom tuning."),
    ("off", "Off", "Only the speaker correction Acer always applies."),
];

/// Run `predator-audio` with `args`; `done` gets (success, stdout, stderr) on the main loop.
fn run(args: &[&str], done: impl FnOnce(bool, String, String) + 'static) {
    let mut argv = vec![std::ffi::OsStr::new("predator-audio")];
    argv.extend(args.iter().map(std::ffi::OsStr::new));
    let p = match gio::Subprocess::newv(&argv, gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE) {
        Ok(p) => p,
        Err(e) => return done(false, String::new(), e.to_string()),
    };
    let proc = p.clone();
    p.communicate_utf8_async(None, gio::Cancellable::NONE, move |r| match r {
        Ok((out, err)) => {
            let ok = proc.is_successful();
            done(ok, out.map(|s| s.to_string()).unwrap_or_default(), err.map(|s| s.to_string()).unwrap_or_default())
        }
        Err(e) => done(false, String::new(), e.to_string()),
    });
}

fn toast(overlay: &adw::ToastOverlay, text: &str) {
    overlay.add_toast(adw::Toast::new(text.trim().trim_start_matches("predator-audio: ").lines().next().unwrap_or("")));
}

pub fn audio(toasts: &adw::ToastOverlay) -> gtk::Widget {
    let (sw, c) = page("Audio");

    let state = card("DTS:X Ultra");
    let status = label("…", "");
    state.append(&status);
    let detail = label("", "dim");
    state.append(&detail);
    let setup = gtk::Button::builder().label("Install Acer's DTS files").halign(gtk::Align::Start).css_classes(["suggested-action"]).visible(false).build();
    state.append(&setup);
    c.append(&state);

    let modes = card("Sound mode");
    let flow = gtk::FlowBox::builder().selection_mode(gtk::SelectionMode::None).max_children_per_line(4).min_children_per_line(2).homogeneous(true).row_spacing(8).column_spacing(8).build();
    let buttons: Rc<RefCell<Vec<(&str, gtk::ToggleButton)>>> = Rc::default();
    for (key, name, what) in SOUNDS {
        let b = vbox(2);
        b.append(&label(name, "mode-name"));
        b.append(&label(what, "dim"));
        let tb = gtk::ToggleButton::builder().child(&b).css_classes(["mode-card"]).build();
        if let Some((_, first)) = buttons.borrow().first() {
            tb.set_group(Some(first));
        }
        let t = toasts.clone();
        tb.connect_clicked(move |tb| {
            if tb.is_active() {
                let t = t.clone();
                run(&["mode", key], move |ok, _, err| if !ok { toast(&t, &err) });
            }
        });
        flow.insert(&tb, -1);
        buttons.borrow_mut().push((key, tb));
    }
    modes.append(&flow);
    modes.append(&label(
        "Acer's own tuning for this laptop, chosen per output: speakers, headphones (jack or Bluetooth) or an external speaker. The output is picked automatically.",
        "dim",
    ));
    c.append(&modes);

    // Headphones: DTS's tuning for a model, from the profiles imported out of Acer's DTS Utility package.
    let hp = card("Headphones");
    let models = gtk::StringList::new(&[]);
    let ids: Rc<RefCell<Vec<Option<String>>>> = Rc::default();
    let combo = adw::ComboRow::builder()
        .title("Model")
        .subtitle("DTS's tuning for your headphones, used when sound goes to headphones")
        .model(&models)
        .expression(gtk::PropertyExpression::new(gtk::StringObject::static_type(), None::<gtk::Expression>, "string"))
        .enable_search(true)
        .search_match_mode(gtk::StringFilterMatchMode::Substring)
        .build();
    let import = gtk::Button::builder().label("Import DTS's headphone profiles").halign(gtk::Align::Start).visible(false).build();
    let hp_group = adw::PreferencesGroup::new();
    hp_group.add(&combo);
    hp.append(&hp_group);
    hp.append(&import);
    hp.append(&label("Listed models get their own tuning. For others, pick the generic kind (Generic Earbuds, Generic Over-Ear Headphones…).", "dim"));
    c.append(&hp);

    // Purified Voice: noise suppression on the microphone.
    let mic = card("Microphone");
    let voice = adw::SwitchRow::builder().title("Purified Voice").subtitle("Removes background noise from your voice in calls and recordings").build();
    let mic_group = adw::PreferencesGroup::new();
    mic_group.add(&voice);
    mic.append(&mic_group);
    c.append(&mic);

    // Set while the page itself updates the widgets, so that does not run commands.
    let updating = Rc::new(Cell::new(false));

    // Refresh when the page is shown and after actions: nothing is polled.
    let refresh: Rc<dyn Fn()> = {
        let (status, detail, setup, buttons) = (status.clone(), detail.clone(), setup.clone(), buttons.clone());
        let (models, ids, combo, import, voice, updating) =
            (models.clone(), ids.clone(), combo.clone(), import.clone(), voice.clone(), updating.clone());
        Rc::new(move || {
            let (status, detail, setup, buttons) = (status.clone(), detail.clone(), setup.clone(), buttons.clone());
            let (models, ids, combo, import, voice, updating) =
                (models.clone(), ids.clone(), combo.clone(), import.clone(), voice.clone(), updating.clone());
            run(&["status", "--json"], move |ok, out, err| {
                let s: Value = serde_json::from_str(&out).unwrap_or_default();
                if !ok || s.is_null() {
                    status.set_label("● predator-audio is not installed");
                    detail.set_label(err.trim());
                    return;
                }
                let installed = s["installed"] == true;
                let running = !s["node"].is_null();
                status.set_label(match (installed, running) {
                    (true, true) => "● Active",
                    (true, false) => "● Installed, service not running",
                    (false, _) => "● Acer's DTS files are not installed",
                });
                status.set_css_classes(&[if installed && running { "success" } else { "warning" }]);
                detail.set_label(if running {
                    ""
                } else if installed {
                    "Start it with: systemctl --user enable --now predator-audio"
                } else {
                    "They come from Acer's driver package for this laptop (about 13 MB)."
                });
                setup.set_visible(!installed);
                for (key, b) in buttons.borrow().iter() {
                    b.set_active(s["mode"] == *key);
                }
                updating.set(true);
                voice.set_active(s["voice"] == true);
                updating.set(false);
                let chosen = s["headphones"].as_str().map(str::to_owned);
                run(&["headphones", "list", "--json"], move |ok, out, _| {
                    let list: Vec<Value> = if ok { serde_json::from_str(&out).unwrap_or_default() } else { Vec::new() };
                    import.set_visible(list.is_empty());
                    combo.set_sensitive(!list.is_empty());
                    let mut new_ids = vec![None];
                    let mut names = vec!["Acer's own tuning".to_owned()];
                    for p in &list {
                        new_ids.push(p["id"].as_str().map(str::to_owned));
                        names.push(p["label"].as_str().unwrap_or("?").to_owned());
                    }
                    updating.set(true);
                    if *ids.borrow() != new_ids {
                        let names: Vec<&str> = names.iter().map(String::as_str).collect();
                        models.splice(0, models.n_items(), &names);
                        *ids.borrow_mut() = new_ids;
                    }
                    let at = ids.borrow().iter().position(|i| *i == chosen).unwrap_or(0);
                    combo.set_selected(at as u32);
                    updating.set(false);
                });
            });
        })
    };
    let r = refresh.clone();
    sw.connect_map(move |_| r());
    let (t, ids2, upd) = (toasts.clone(), ids.clone(), updating.clone());
    combo.connect_selected_notify(move |c| {
        if upd.get() {
            return;
        }
        let id = ids2.borrow().get(c.selected() as usize).cloned().flatten();
        let t = t.clone();
        let args: Vec<String> = match id {
            Some(id) => vec!["headphones".into(), "set".into(), id],
            None => vec!["headphones".into(), "off".into()],
        };
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        run(&args, move |ok, _, err| if !ok { toast(&t, &err) });
    });
    let (t, upd, r) = (toasts.clone(), updating.clone(), refresh.clone());
    voice.connect_active_notify(move |v| {
        if upd.get() {
            return;
        }
        let (t, r) = (t.clone(), r.clone());
        run(&["voice", if v.is_active() { "on" } else { "off" }], move |ok, _, err| {
            if !ok {
                toast(&t, &err);
            }
            r();
        });
    });
    let (t, r) = (toasts.clone(), refresh.clone());
    import.connect_clicked(move |b| {
        b.set_sensitive(false);
        b.set_label("Importing…");
        let (t, r, b) = (t.clone(), r.clone(), b.clone());
        run(&["headphones", "import"], move |ok, out, err| {
            b.set_sensitive(true);
            b.set_label("Import DTS's headphone profiles");
            toast(&t, if ok { &out } else { &err });
            r();
        });
    });
    let (t, r) = (toasts.clone(), refresh.clone());
    setup.connect_clicked(move |b| {
        b.set_sensitive(false);
        b.set_label("Installing…");
        let (t, r, b) = (t.clone(), r.clone(), b.clone());
        run(&["setup"], move |ok, out, err| {
            b.set_sensitive(true);
            b.set_label("Install Acer's DTS files");
            toast(&t, if ok { &out } else { &err });
            r();
        });
    });
    sw.upcast()
}

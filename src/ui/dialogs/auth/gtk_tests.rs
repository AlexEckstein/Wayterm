use super::*;

fn server_challenge(text: &str, prompts: usize) -> Challenge {
    let prompt = ChallengePrompt {
        prompt: text.into(),
        echo: false,
    };
    Challenge {
        asker: Asker::Server {
            name: Some(text.into()),
        },
        instructions: Some(text.into()),
        prompts: vec![prompt; prompts],
    }
}

fn labels(widget: &gtk4::Widget) -> Vec<gtk4::Label> {
    let mut found: Vec<gtk4::Label> = widget.downcast_ref().cloned().into_iter().collect();
    let mut child = widget.first_child();
    while let Some(widget) = child {
        found.extend(labels(&widget));
        child = widget.next_sibling();
    }
    found
}

pub(in crate::ui) fn server_text_is_plain_wrapped_and_scrolls() {
    let text = format!("<b>bold</b> _x {}", "wide ".repeat(190));
    let (form, entries) = challenge_form("alex@bastion asks:", &server_challenge(&text, 16));
    assert_eq!(entries.len(), 16);
    let servers: Vec<_> = labels(form.upcast_ref())
        .into_iter()
        .filter(|label| label.label().starts_with("<b>"))
        .collect();
    assert_eq!(servers.len(), 18, "the name, the instructions, each prompt");
    for label in servers {
        assert!(label.text().starts_with("<b>bold</b> _x"));
        assert!(!label.uses_markup() && label.wraps());
    }
    let (_, width, _, _) = form.measure(gtk4::Orientation::Horizontal, -1);
    let (_, height, _, _) = form.measure(gtk4::Orientation::Vertical, width);
    assert!(width < 800, "{width} px wide");
    assert!(height < 700, "{height} px high");
}

pub(in crate::ui) fn answers_are_read_as_typed() {
    let mut challenge = server_challenge("Code:", 3);
    challenge.prompts[1].echo = true;
    let (_, entries) = challenge_form("alex@bastion asks:", &challenge);
    let typed = ["  påss 🔑 ", "123456", ""];
    for (entry, text) in entries.iter().zip(typed) {
        entry.set_text(text);
    }
    let read: Vec<_> = entries.iter().map(typed_secret).collect();
    assert_eq!(read, typed.map(|text| Zeroizing::new(text.to_string())));
}

pub(in crate::ui) fn only_a_servers_dialog_carries_the_note() {
    let texts = |heading: &str, challenge: &Challenge| -> Vec<String> {
        let (form, _) = challenge_form(heading, challenge);
        let shown = labels(form.upcast_ref());
        shown.iter().map(|label| label.text().into()).collect()
    };
    let server = texts("alex@bastion asks:", &server_challenge("Code:", 1));
    assert_eq!(server[..2], ["alex@bastion asks:", SERVER_NOTE]);
    let own = Challenge::own("Passphrase: ", Some("hint"));
    assert_eq!(texts("own", &own), ["own", "hint", "Passphrase:"]);
}

/// Without a dialog a prompt belongs to the first window, else to the newest
/// dialog, and it ends unanswered when that dialog goes.
pub(in crate::ui) fn a_prompt_belongs_to_the_open_dialog_and_goes_with_it() {
    let first = top_level_parent();
    let main = gtk4::Window::new();
    main.present();
    let first = first.or(Some(main.clone()));
    let dialog = Modal::<()>::new("dialog", Some(&main)).window;
    assert_eq!(top_level_parent(), first, "it is not shown yet");
    dialog.present();
    let nested = Modal::<()>::new("nested", Some(dialog.upcast_ref())).window;
    nested.present();
    assert_eq!(top_level_parent().as_ref(), Some(nested.upcast_ref()));
    nested.destroy();
    drop(nested);
    assert_eq!(top_level_parent().as_ref(), Some(dialog.upcast_ref()));

    let seen = std::rc::Rc::new(std::cell::Cell::new(false));
    let prompted = seen.clone();
    // The last reference goes too, or the window is only hidden.
    glib::idle_add_local_once(move || {
        let prompt = top_level_parent().expect("the prompt");
        prompted.set(prompt.transient_for().as_ref() == Some(dialog.upcast_ref()));
        dialog.destroy();
    });
    let challenge = Challenge::own("Password:", None);
    assert_eq!(run_challenges("web", "heading", &challenge), None);
    assert!(seen.get(), "the prompt is over the dialog");
    assert_eq!(top_level_parent(), first);
    main.destroy();
}

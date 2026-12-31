mod clipboard;
mod graphics;
mod input;
mod links;
mod notifications;
mod screen;
mod search;
mod selection;

use super::*;

fn engine() -> Engine {
    Engine::new(20, 5).expect("engine")
}

fn frame(engine: &Engine) -> Frame {
    let mut frame = Frame::default();
    assert!(engine.snapshot(&mut frame));
    frame
}

#[test]
fn rust_mirrors_match_the_c_layout() {
    use ffi::{WtKey, WtPixels};
    /// A mirror's name, then its size and field offsets as
    /// `wt_ghostty_layout` lists them. The pattern stops the build when a
    /// field is left out.
    macro_rules! layout {
        ($mirror:ident { $($field:ident),+ }) => {{
            let _ = |mirror: &$mirror| {
                let $mirror { $($field: _),+ } = mirror;
            };
            let size = std::mem::size_of::<$mirror>();
            let layout = vec![size, $(std::mem::offset_of!($mirror, $field)),+];
            (stringify!($mirror), layout)
        }};
    }
    let structs = [
        layout!(Cell {
            codepoint,
            fg,
            bg,
            underline_rgb,
            flags,
            has_bg,
            underline_has_rgb,
            underline,
            grapheme_len,
            link,
            wraps,
            grapheme
        }),
        layout!(FrameInfo {
            cols,
            rows,
            cursor_x,
            cursor_y,
            cursor_visible,
            fg,
            bg,
            cursor_rgb,
            cursor_has_rgb,
            cursor_style,
            cursor_blinking,
            continued
        }),
        layout!(Span {
            row,
            start,
            end,
            current
        }),
        layout!(Placement {
            generation,
            image_id,
            z,
            col,
            row,
            offset_x,
            offset_y,
            width,
            height,
            source_x,
            source_y,
            source_width,
            source_height,
            layer
        }),
        layout!(WtPixels {
            data,
            len,
            width,
            height,
            format
        }),
        layout!(WtKey {
            keysym,
            keycode,
            unshifted,
            latin,
            mods,
            utf8,
            utf8_len
        }),
        layout!(MouseEvent {
            action,
            button,
            mods,
            x,
            y,
            width,
            height,
            cell_w,
            cell_h,
            any_pressed
        }),
    ];
    let mut len = 0;
    // SAFETY: the shim returns a static table and sets `len` to its length.
    let mut table = unsafe {
        let start = ffi::wt_ghostty_layout(&mut len);
        std::slice::from_raw_parts(start, len)
    };
    for (name, mirror) in structs {
        let (c, rest) = table.split_at(mirror.len());
        assert_eq!(mirror, c, "{name}: size, then field offsets");
        table = rest;
    }
    assert!(table.is_empty(), "C lists more than Rust does");

    macro_rules! codes {
        ($($code:ident),+ $(,)?) => {
            [$((stringify!($code), ffi::$code as i64)),+]
        };
    }
    let codes = codes![
        SUCCESS,
        OUT_OF_SPACE,
        NO_VALUE,
        EFFECT_PTY,
        EFFECT_BELL,
        EFFECT_PWD,
        EFFECT_CLIPBOARD_SYSTEM,
        EFFECT_CLIPBOARD_PRIMARY,
        CELL_BOLD,
        CELL_ITALIC,
        CELL_STRIKE,
        CELL_INVERSE,
        CELL_SELECTED,
        CELL_INVISIBLE,
        CELL_FAINT,
        CELL_BLINK,
        CURSOR_BAR,
        CURSOR_BLOCK,
        CURSOR_UNDERLINE,
        CURSOR_BLOCK_HOLLOW,
        UNDERLINE_NONE,
        UNDERLINE_SINGLE,
        UNDERLINE_DOUBLE,
        UNDERLINE_CURLY,
        UNDERLINE_DOTTED,
        UNDERLINE_DASHED,
        PAST_LATIN,
        MOD_SHIFT,
        MOD_CTRL,
        MOD_ALT,
        MOD_SUPER,
        MOUSE_PRESS,
        MOUSE_RELEASE,
        MOUSE_MOTION,
        BUTTON_NONE,
        BUTTON_LEFT,
        BUTTON_RIGHT,
        BUTTON_MIDDLE,
        BUTTON_WHEEL_UP,
        BUTTON_WHEEL_DOWN,
        BUTTON_WHEEL_LEFT,
        BUTTON_WHEEL_RIGHT,
        SCROLL_TOP,
        SCROLL_BOTTOM,
        SCROLL_ROWS,
        SCROLL_PROMPTS,
        LAYER_BELOW_BG,
        LAYER_BELOW_TEXT,
        LAYER_ABOVE_TEXT,
        KITTY_STORAGE_LIMIT,
        FORMAT_RGB,
        FORMAT_RGBA,
        FORMAT_GRAY_ALPHA,
        FORMAT_GRAY,
    ];
    // SAFETY: as above.
    let table = unsafe {
        let start = ffi::wt_ghostty_codes(&mut len);
        std::slice::from_raw_parts(start, len)
    };
    assert_eq!(codes.len(), table.len(), "codes listed by C and by Rust");
    for ((name, rust), &c) in codes.into_iter().zip(table) {
        assert_eq!(rust, c, "{name}");
    }
}

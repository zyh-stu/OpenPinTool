//! `show-images` / `hide-images` / `toggle-images`。

use anyhow::Result;

use crate::pin::state;

#[derive(Clone, Copy)]
pub(crate) enum Visibility {
    Show,
    Hide,
    Toggle,
}

pub(crate) fn run(mode: Visibility) -> Result<()> {
    state::cleanup_dead();
    let (visibility, label) = match mode {
        Visibility::Show => (state::Visibility::Show, "images shown"),
        Visibility::Hide => (state::Visibility::Hide, "images hidden"),
        Visibility::Toggle => (state::Visibility::Toggle, "images toggled"),
    };
    state::set_visibility(visibility)?;
    println!("{label}");
    Ok(())
}

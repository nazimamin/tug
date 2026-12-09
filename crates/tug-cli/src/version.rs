//! `tug version`: the line `tug --version` prints, `tug <version>`.

use crate::execute::Context;
use crate::exit::Exit;
use crate::out::Line;

/// `tug version`, in `context`.
pub(crate) fn run(context: &mut Context) -> Exit {
    context.print(&Line::of("tug ").word(env!("CARGO_PKG_VERSION")));
    Exit::SUCCESS
}

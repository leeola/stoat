//! The language servers the status bar lists for the focused buffer.
//!
//! The list derives from the registry and holds across frames, so a steady frame
//! refreshes only each server's busy flag. It holds no paint of its own, so it
//! sits with the language server state it reads.

use crate::{
    buffer::BufferId,
    buffer_registry::BufferRegistry,
    lsp::{progress::LspProgressMap, registry::LspRegistry},
};

/// One language server as the status bar shows it.
pub struct StatusServer {
    /// The abbreviation the server status popout paints, from
    /// [`lsp_short_name`].
    pub(crate) short: String,
    /// The server's own name, which the status bar paints and the busy lookup
    /// is keyed by.
    pub(crate) name: String,
    /// Whether the server has work-done progress in flight, which drives the
    /// badge's spinner glyph.
    pub(crate) busy: bool,
}

/// The status bar's server list for the focused buffer, held across frames.
///
/// Deriving it costs a string for the language, a vector of server names, and
/// three allocations per server for the abbreviation, none of which moves unless
/// the focus or the registry's server set does. Only [`StatusServer::busy`]
/// changes per frame, and that is a map lookup.
#[derive(Default)]
pub(crate) struct LspServerList {
    /// Focused buffer the names were derived for, `None` when the focused pane
    /// holds no editor.
    buffer: Option<BufferId>,
    /// [`LspRegistry::generation`] the names were derived at.
    generation: u64,
    servers: Vec<StatusServer>,
}

impl LspServerList {
    /// Bring the list up to date for `buffer` and hand back what the bar paints.
    ///
    /// Rebuilds the names only when the focus or the server set has moved since
    /// the last call, then refreshes every busy flag, which is the only part a
    /// steady frame can change.
    pub(crate) fn refresh(
        &mut self,
        buffer: Option<BufferId>,
        buffers: &BufferRegistry,
        registry: &LspRegistry,
        progress: &LspProgressMap,
    ) -> &[StatusServer] {
        let generation = registry.generation();
        if self.buffer != buffer || self.generation != generation {
            self.buffer = buffer;
            self.generation = generation;
            self.servers.clear();

            let language =
                buffer.and_then(|buffer| crate::lsp::session::lsp_language_name(buffers, buffer));
            if let Some(language) = language {
                self.servers
                    .extend(
                        registry
                            .names_for_language(&language)
                            .into_iter()
                            .map(|name| StatusServer {
                                short: lsp_short_name(&name),
                                name,
                                busy: false,
                            }),
                    );
            }
        }

        for server in &mut self.servers {
            server.busy = progress.server_busy(&server.name);
        }
        &self.servers
    }
}

/// A short uppercase abbreviation of an LSP server name for its status-bar badge.
///
/// A multi-token name takes the initial of each token ("rust-analyzer" -> "RA");
/// a single token takes its first two characters ("pyright" -> "PY"). Clamped to
/// three characters so a long name still reads as a compact fixture.
pub(crate) fn lsp_short_name(name: &str) -> String {
    let tokens: Vec<&str> = name.split(['-', '_']).filter(|t| !t.is_empty()).collect();
    let letters: String = if tokens.len() > 1 {
        tokens
            .iter()
            .filter_map(|token| token.chars().next())
            .collect()
    } else {
        name.chars().take(2).collect()
    };
    letters
        .chars()
        .take(3)
        .collect::<String>()
        .to_ascii_uppercase()
}

#[cfg(test)]
mod tests {
    #[test]
    fn lsp_short_name_abbreviates_server_names() {
        use super::lsp_short_name;
        assert_eq!(lsp_short_name("rust-analyzer"), "RA");
        assert_eq!(lsp_short_name("pyright"), "PY");
        assert_eq!(lsp_short_name("typescript-language-server"), "TLS");
        assert_eq!(lsp_short_name("gopls"), "GO");
    }
}

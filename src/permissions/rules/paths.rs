// Part paths of `rules.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

/// A prefix rule is a convenience over exact rules, not isolation: it bounds what the
/// command text starts with, the sandbox and the tool class level bound what it does.
#[derive(Clone, Debug)]
pub struct Call {
    exact: Option<String>,
    prefixes: Vec<String>,
    /// Restrictive prefix candidates: normalized quoting, executable basenames,
    /// assignments and bounded literal wrapper chains. Matched against Deny/Ask only.
    restricted: Vec<String>,
    /// An execution form could not be resolved literally; a matching grant becomes Ask.
    ambiguous: bool,
    plain: bool,
    paths: Vec<PathKey>,
    /// A path or alias that could not be normalized safely; never let it disappear.
    unresolved: bool,
    operation: &'static str,
    fold: Fold,
    context: Option<PathContext>,
}

impl PartialEq for Call {
    fn eq(&self, other: &Self) -> bool {
        self.exact == other.exact
            && self.prefixes == other.prefixes
            && self.restricted == other.restricted
            && self.ambiguous == other.ambiguous
            && self.plain == other.plain
            && self.paths == other.paths
            && self.unresolved == other.unresolved
            && self.operation == other.operation
            && self.fold == other.fold
    }
}

impl Eq for Call {}

type PathExpander = fn(&str) -> Option<String>;

#[derive(Clone, Debug, PartialEq, Eq)]
enum AbsPrefix {
    Drive(char),
    PosixRoot,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AbsKey {
    prefix: AbsPrefix,
    parts: Vec<String>,
}

impl AbsKey {
    fn parent(&self) -> Option<Self> {
        let (_, parent) = self.parts.split_last()?;
        Some(Self {
            prefix: self.prefix.clone(),
            parts: parent.to_vec(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AbsRoot {
    key: AbsKey,
    text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResolvedPath {
    key: AbsKey,
    text: String,
    parts: Vec<String>,
}

#[derive(Clone, Debug)]
struct PathContext {
    windows: bool,
    fold: Fold,
    root: AbsRoot,
    extras: Vec<(String, AbsRoot)>,
    expand: PathExpander,
}

fn identity_expand(text: &str) -> Option<String> {
    Some(text.to_owned())
}

#[cfg(windows)]
fn host_expand(text: &str) -> Option<String> {
    let normalized = crate::sandbox::normalize_permission_path(Path::new(text)).ok()?;
    Some(normalized.to_string_lossy().into_owned())
}

fn default_expand() -> PathExpander {
    #[cfg(windows)]
    {
        host_expand
    }
    #[cfg(not(windows))]
    {
        identity_expand
    }
}

fn short_name_unresolved(part: &str) -> bool {
    #[cfg(any(windows, test))]
    {
        crate::sandbox::is_short_segment(part)
    }
    #[cfg(not(any(windows, test)))]
    {
        let _ = part;
        false
    }
}

/// The drive path behind a `\\?\` verbatim spelling, which is how the host reports an
/// already-normalized path. Device, UNC and volume forms keep no drive path.
fn verbatim_text(raw: &str) -> Option<String> {
    let slashed = raw.replace('\\', "/");
    let rest = slashed.strip_prefix("//?/")?;
    let bytes = rest.as_bytes();
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':').then(|| rest.to_owned())
}

fn trusted_text(raw: &str, windows: bool) -> Option<String> {
    if !windows {
        return Some(raw.to_owned());
    }
    if raw.replace('\\', "/").starts_with("//?/") {
        return verbatim_text(raw);
    }
    Some(raw.to_owned())
}

fn is_absolute_target(raw: &str, windows: bool) -> std::result::Result<bool, ()> {
    if raw.is_empty() {
        return Ok(false);
    }
    let bytes = raw.as_bytes();
    if windows {
        if bytes[0] == b'\\' || bytes[0] == b'/' {
            return Err(());
        }
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            if bytes.len() == 2 || !matches!(bytes[2], b'\\' | b'/') {
                return Err(());
            }
            return Ok(true);
        }
        return Ok(false);
    }
    if raw.starts_with("//") {
        return Err(());
    }
    Ok(raw.starts_with('/'))
}

fn parent_part(part: &str, windows: bool) -> bool {
    if !windows {
        return part == "..";
    }
    let base = part.split(':').next().unwrap_or(part);
    base.chars().all(|c| c == '.' || c == ' ') && base.chars().filter(|&c| c == '.').count() >= 2
}

fn split_absolute(raw: &str, windows: bool) -> std::result::Result<(AbsPrefix, Vec<String>), ()> {
    if windows {
        let bytes = raw.as_bytes();
        if bytes.len() < 3
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || !matches!(bytes[2], b'\\' | b'/')
        {
            return Err(());
        }
        let drive = (bytes[0] as char).to_ascii_uppercase();
        let parts = raw[2..]
            .split(['\\', '/'])
            .filter(|part| !part.is_empty() && *part != ".")
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if parts.iter().any(|part| parent_part(part, true) || part.contains('?')) {
            return Err(());
        }
        return Ok((AbsPrefix::Drive(drive), parts));
    }
    if raw.starts_with("//") || !raw.starts_with('/') {
        return Err(());
    }
    let parts = raw
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if parts.iter().any(|part| parent_part(part, false)) {
        return Err(());
    }
    Ok((AbsPrefix::PosixRoot, parts))
}

fn lookup_part(part: &str, windows: bool) -> String {
    if windows {
        part.split(':')
            .next()
            .unwrap_or_default()
            .trim_end_matches([' ', '.'])
            .to_owned()
    } else {
        part.to_owned()
    }
}

fn lookup_parts(parts: &[String], windows: bool) -> Vec<String> {
    parts
        .iter()
        .map(|part| lookup_part(part, windows))
        .filter(|part| !part.is_empty())
        .collect()
}

fn abs_text(prefix: &AbsPrefix, parts: &[String], _windows: bool) -> String {
    match prefix {
        AbsPrefix::Drive(drive) => {
            let mut text = format!("{drive}:\\");
            text.push_str(&parts.join("\\"));
            text
        }
        AbsPrefix::PosixRoot => format!("/{}", parts.join("/")),
    }
}

fn fold_part(part: &str, windows: bool, fold: Fold) -> String {
    let part = lookup_part(part, windows);
    match fold {
        Fold::Insensitive => part.to_lowercase(),
        Fold::Sensitive => part,
    }
}

fn abs_key(prefix: AbsPrefix, parts: &[String], windows: bool, fold: Fold) -> AbsKey {
    AbsKey {
        prefix,
        parts: parts
            .iter()
            .map(|part| fold_part(part, windows, fold))
            .filter(|part| !part.is_empty())
            .collect(),
    }
}

fn normalize_absolute_text(
    raw: &str,
    windows: bool,
    fold: Fold,
    expand: PathExpander,
) -> std::result::Result<ResolvedPath, ()> {
    let (prefix, parts) = split_absolute(raw, windows)?;
    let lookup = lookup_parts(&parts, windows);
    let input = abs_text(&prefix, &lookup, windows);
    let expanded = expand(&input).ok_or(())?;
    let (expanded_prefix, expanded_parts) = split_absolute(&expanded, windows)?;
    if windows {
        for part in &expanded_parts {
            if short_name_unresolved(&lookup_part(part, true)) {
                return Err(());
            }
        }
    }
    let key = abs_key(expanded_prefix.clone(), &expanded_parts, windows, fold);
    let clean = lookup_parts(&expanded_parts, windows);
    let text = abs_text(&expanded_prefix, &clean, windows);
    Ok(ResolvedPath {
        key,
        text,
        parts: clean,
    })
}

fn relative_key(target: &AbsKey, root: &AbsKey, _fold: Fold) -> Option<String> {
    if target.prefix != root.prefix || target.parts.len() < root.parts.len() {
        return None;
    }
    if !target
        .parts
        .iter()
        .zip(&root.parts)
        .all(|(a, b)| a == b)
    {
        return None;
    }
    Some(target.parts[root.parts.len()..].join("/"))
}

impl PathContext {
    fn new(
        windows: bool,
        fold: Fold,
        root_text: &str,
        extras: Vec<(String, String)>,
        expand: PathExpander,
    ) -> Option<Self> {
        let root_text = trusted_text(root_text, windows)?;
        let root = normalize_absolute_text(&root_text, windows, fold, expand).ok()?;
        let root = AbsRoot {
            key: root.key,
            text: root.text,
        };
        let extras = extras
            .into_iter()
            .filter_map(|(alias, text)| {
                let text = trusted_text(&text, windows)?;
                let resolved = normalize_absolute_text(&text, windows, fold, expand).ok()?;
                Some((
                    alias,
                    AbsRoot {
                        key: resolved.key,
                        text: resolved.text,
                    },
                ))
            })
            .collect();
        Some(Self {
            windows,
            fold,
            root,
            extras,
            expand,
        })
    }

    fn from_tools(tools: &Tools, fold: Fold) -> Option<Self> {
        let windows = cfg!(windows);
        let expand = default_expand();
        #[cfg(windows)]
        let root_text = crate::sandbox::normalize_permission_root(tools.root_path())
            .ok()?
            .to_string_lossy()
            .into_owned();
        #[cfg(not(windows))]
        let root_text = tools.root_path().to_str()?.to_owned();
        let extras = tools
            .extra_dirs()
            .into_iter()
            .filter_map(|(alias, path)| {
                #[cfg(windows)]
                let text = crate::sandbox::normalize_permission_root(&path)
                    .ok()?
                    .to_string_lossy()
                    .into_owned();
                #[cfg(not(windows))]
                let text = path.to_str()?.to_owned();
                Some((alias, text))
            })
            .collect();
        Self::new(windows, fold, &root_text, extras, expand)
    }

    fn split_relative(raw: &str, windows: bool) -> std::result::Result<Vec<String>, ()> {
        if is_absolute_target(raw, windows)? {
            return Err(());
        }
        let parts = if windows {
            raw.split(['\\', '/'])
                .filter(|part| !part.is_empty() && *part != ".")
                .map(str::to_owned)
                .collect::<Vec<_>>()
        } else {
            raw.split('/')
                .filter(|part| !part.is_empty() && *part != ".")
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        if parts.iter().any(|part| parent_part(part, windows)) {
            return Err(());
        }
        Ok(parts)
    }

    fn append(&self, base: &AbsRoot, parts: &[String]) -> String {
        let separator = if self.windows { '\\' } else { '/' };
        let mut text = base.text.clone();
        for part in parts {
            if !text.ends_with(separator) {
                text.push(separator);
            }
            text.push_str(part);
        }
        text
    }

    fn normalize_relative(&self, base: &AbsRoot, raw: &str) -> std::result::Result<ResolvedPath, ()> {
        let parts = Self::split_relative(raw, self.windows)?;
        let lookup = lookup_parts(&parts, self.windows);
        let text = self.append(base, &lookup);
        normalize_absolute_text(&text, self.windows, self.fold, self.expand)
    }

    fn resolve_target(&self, raw: &str) -> std::result::Result<ResolvedPath, ()> {
        Ok(self.locate(raw)?.0)
    }

    /// The target and every key it has beneath a root containing it: an attachment and a
    /// directory attached below it give one file one key per containing root, so a
    /// restrictive rule spelled against either root still names it.
    fn locate(&self, raw: &str) -> std::result::Result<(ResolvedPath, Vec<PathKey>), ()> {
        let (target, verbatim) = if let Some(value) = raw.strip_prefix('@') {
            let (alias, rest) = value.split_once('/').unwrap_or((value, "."));
            let Some((_, base)) = self.extras.iter().find(|(name, _)| name == alias) else {
                return Err(());
            };
            (self.normalize_relative(base, rest)?, false)
        } else if self.windows && let Some(text) = verbatim_text(raw) {
            // A verbatim drive spelling is how the host hands back an authorized attachment;
            // every other verbatim, device or UNC form stays refused.
            (
                normalize_absolute_text(&text, self.windows, self.fold, self.expand)?,
                true,
            )
        } else if is_absolute_target(raw, self.windows)? {
            (
                normalize_absolute_text(raw, self.windows, self.fold, self.expand)?,
                false,
            )
        } else {
            (self.normalize_relative(&self.root, raw)?, false)
        };
        let mut keys: Vec<PathKey> = Vec::new();
        for (root, base) in std::iter::once(&self.root)
            .chain(self.extras.iter().map(|(_, root)| root))
            .enumerate()
        {
            if let Some(rel) = relative_key(&target.key, &base.key, self.fold) {
                let key = PathKey { root, rel };
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
        // A verbatim spelling is accepted only inside an authorized attachment root.
        if verbatim && keys.is_empty() {
            return Err(());
        }
        Ok((target, keys))
    }

    fn keys_for(&self, raw: &str) -> std::result::Result<Vec<PathKey>, ()> {
        if let Ok((_, keys)) = self.locate(raw) {
            return Ok(keys);
        }
        self.traversal_keys(raw).ok_or(())
    }

    /// The keys a stored rule spelling names, kept to the scope it was spelled in: a
    /// relative rule names the workspace root and an `@alias` rule names that
    /// attachment, so attaching a directory never rebases a rule onto another root's
    /// alias key of the same path.
    fn rule_keys(&self, raw: &str) -> std::result::Result<Vec<PathKey>, ()> {
        let (keys, scope) = if let Ok((_, keys)) = self.locate(raw) {
            let scope = if let Some(value) = raw.strip_prefix('@') {
                let alias = value.split_once('/').unwrap_or((value, ".")).0;
                Some(self.extras.iter().position(|(name, _)| name == alias).ok_or(())? + 1)
            } else if is_absolute_target(raw, self.windows).unwrap_or(true) {
                // An absolute spelling names one file under every root containing it.
                None
            } else {
                Some(0)
            };
            (keys, scope)
        } else {
            (self.traversal_keys(raw).ok_or(())?, Some(0))
        };
        Ok(match scope {
            Some(root) => keys.into_iter().filter(|key| key.root == root).collect(),
            None => keys,
        })
    }

    /// A plain relative spelling the tool itself refuses (parent traversal) never
    /// reaches the filesystem; stored rules keep comparing its literal folded key.
    /// Attachments, absolute, verbatim, device and UNC forms stay unresolved.
    fn traversal_keys(&self, raw: &str) -> Option<Vec<PathKey>> {
        (!raw.starts_with('@')
            && matches!(is_absolute_target(raw, self.windows), Ok(false))
            && raw
                .split(|c: char| c == '/' || (self.windows && c == '\\'))
                .any(|part| parent_part(part, self.windows)))
            .then(|| {
                path_key_fold(raw, self.fold)
                    .into_iter()
                    .map(|rel| PathKey { root: 0, rel })
                    .collect()
            })
    }

    /// The parent of `resolved` as the filesystem canonicalizes it, so a configuration
    /// directory reached through a link stays equivalent to its real path.
    fn canonical_parent(&self, resolved: &ResolvedPath) -> Option<AbsKey> {
        let (_, parent) = resolved.parts.split_last()?;
        let text = abs_text(&resolved.key.prefix, parent, self.windows);
        let canonical = Path::new(&text).canonicalize().ok()?;
        path_key(canonical.to_str()?, self.windows, self.fold, self.expand)
    }
}

fn path_key_fold(path: &str, fold: Fold) -> Option<String> {
    let parts = Tools::parts(path).ok()?;
    let fold_part = |part: &str| -> String {
        #[cfg(windows)]
        let part = part
            .split(':')
            .next()
            .unwrap_or_default()
            .trim_end_matches([' ', '.']);
        match fold {
            Fold::Insensitive => part.to_lowercase(),
            Fold::Sensitive => part.to_owned(),
        }
    };
    Some(parts.iter().map(|part| fold_part(part)).collect::<Vec<_>>().join("/"))
}

fn below_fold(path: &str, root: &str, fold: Fold) -> bool {
    if root.is_empty() {
        return true;
    }
    match fold {
        Fold::Sensitive => {
            path == root || path.strip_prefix(root).is_some_and(|s| s.starts_with('/'))
        }
        Fold::Insensitive => {
            let path = path.to_lowercase();
            let root = root.to_lowercase();
            path == root || path.strip_prefix(&root).is_some_and(|s| s.starts_with('/'))
        }
    }
}

impl Call {
    /// What `name(args)` matches, given the exact rule the caller would store for it.
    pub fn new(name: &str, args: &str, exact: Option<String>) -> Self {
        Self::for_tools(name, args, exact, None)
    }

    pub fn for_tools(name: &str, args: &str, exact: Option<String>, tools: Option<&Tools>) -> Self {
        Self::for_tools_folded(name, args, exact, tools, platform_fold())
    }

    fn for_tools_folded(
        name: &str,
        args: &str,
        exact: Option<String>,
        tools: Option<&Tools>,
        fold: Fold,
    ) -> Self {
        let context = tools.map(|tools| PathContext::from_tools(tools, fold));
        Self::with_context(name, args, exact, fold, context)
    }

    fn with_context(
        name: &str,
        args: &str,
        exact: Option<String>,
        fold: Fold,
        context: Option<Option<PathContext>>,
    ) -> Self {
        let data: Value = serde_json::from_str(args).unwrap_or(Value::Null);
        let command = match name {
            "shell" | "background_run" => data["command"].as_str().unwrap_or(""),
            _ => "",
        };
        let operation = match name {
            "read_file" | "view_image" => "read",
            "office_create" | "write_file" | "edit_file" | "apply_patch" | "screenshot" => "write",
            "grep_search" => "grep",
            "find_files" => "find",
            "list_dir" => "list",
            _ => "",
        };
        let keys = |path: &str| -> std::result::Result<Vec<PathKey>, ()> {
            match &context {
                Some(Some(context)) => context.keys_for(path),
                Some(None) => Err(()),
                None => Ok(path_key_fold(path, fold)
                    .into_iter()
                    .map(|rel| PathKey { root: 0, rel })
                    .collect()),
            }
        };
        let mut unresolved = false;
        let mut path_keys = |path: &str| -> Vec<PathKey> {
            match keys(path) {
                Ok(value) => value,
                Err(()) => {
                    unresolved = true;
                    Vec::new()
                }
            }
        };
        let paths = match name {
            "apply_patch" => Tools::patch_targets(data["patch"].as_str().unwrap_or_default())
                .flat_map(&mut path_keys)
                .collect(),
            "find_files" => vec![PathKey { root: 0, rel: String::new() }],
            _ if !operation.is_empty() => {
                let default = if name == "screenshot" { "screenshot.png" } else { "." };
                path_keys(data["path"].as_str().unwrap_or(default))
            }
            _ => Vec::new(),
        };
        let (restricted, ambiguous) = restricted_prefixes(command);
        Self {
            paths,
            operation,
            exact,
            prefixes: prefixes(command),
            restricted,
            ambiguous,
            plain: plain(command),
            fold,
            unresolved,
            context: context.flatten(),
        }
    }

    #[cfg(test)]
    fn for_simulated_windows_folded_with(
        name: &str,
        args: &str,
        exact: Option<String>,
        root: &str,
        extras: &[(&str, &str)],
        expand: PathExpander,
    ) -> Self {
        let extras = extras
            .iter()
            .map(|(alias, path)| ((*alias).to_owned(), (*path).to_owned()))
            .collect();
        let context = PathContext::new(true, Fold::Insensitive, root, extras, expand);
        Self::with_context(name, args, exact, Fold::Insensitive, Some(context))
    }

    /// The strictest level among the stored rules this call matches, `Deny` before `Ask`
    /// before `Allow`, or `None` when none does. An allow prefix counts only for a plain
    /// command and never from an untrusted project; an exact rule behaves as [`resolve`].
    pub fn resolve(&self, root: Option<&Path>) -> Result<Option<Level>> {
        if self.exact.is_none()
            && self.prefixes.is_empty()
            && self.paths.is_empty()
            && self.restricted.is_empty()
            && !self.ambiguous
            && !self.unresolved
        {
            return Ok(None);
        }
        Ok(self.strictest(&Files::read(root)?))
    }

    fn strictest(&self, files: &Files) -> Option<Level> {
        if !self.paths.is_empty() {
            for level in [Level::Deny, Level::Ask] {
                for rules in std::iter::once(&files.global).chain(files.project.iter().map(|(rules, _)| rules)) {
                    if rules.get(level.label()).is_some_and(|entries| entries.iter().any(|entry| self.restricted_by(entry))) {
                        return Some(level);
                    }
                }
            }
        }
        let granted = self
            .exact
            .iter()
            .chain(&self.prefixes)
            .filter_map(|key| files.level(key, self.plain))
            .max();
        let restricted = self
            .restricted
            .iter()
            .filter_map(|key| files.restricted(key))
            .max();
        let level = granted.max(restricted);
        if (self.ambiguous && files.has_restrictive_shell_rule()) || self.unresolved {
            Some(level.unwrap_or(Level::Ask).max(Level::Ask))
        } else {
            level
        }
    }

    fn restricted_by(&self, entry: &str) -> bool {
        let Some((kind, path)) = entry.strip_suffix(')').and_then(|s| s.split_once('(')) else { return false };
        let applies = match kind {
            "read_file" | "view_image" => matches!(self.operation, "read" | "grep"),
            "office_create" | "write_file" | "edit_file" => self.operation == "write",
            "list_dir" => matches!(self.operation, "list" | "grep" | "find"),
            _ => false,
        };
        if !applies { return false; }
        let roots: Vec<PathKey> = match &self.context {
            Some(context) => match context.rule_keys(path) {
                Ok(roots) => roots,
                Err(()) => return true,
            },
            None => path_key_fold(path, self.fold)
                .into_iter()
                .map(|rel| PathKey { root: 0, rel })
                .collect(),
        };
        let fold = self.fold;
        self.paths.iter().any(|target| {
            roots.iter().any(|rule| {
                // An empty key names the root itself, not every root: an attachment
                // scope must not deny unrelated workspace writes. The workspace root
                // keeps its whole-tree scope.
                if rule.rel.is_empty() && rule.root != target.root && rule.root != 0 {
                    return false;
                }
                below_fold(&target.rel, &rule.rel, fold)
                    || (matches!(self.operation, "grep" | "find")
                        && below_fold(&rule.rel, &target.rel, fold))
            })
        })
    }
}

/// Both rule files, read once per decision.
struct Files {
    global: Rules,
    /// The project's rules and whether the project is trusted.
    project: Option<(Rules, bool)>,
}

impl Files {
    fn has_restrictive_shell_rule(&self) -> bool {
        let has_in = |rules: &Rules| {
            [Level::Allow, Level::Deny, Level::Ask].into_iter().any(|level| {
                rules.get(level.label()).is_some_and(|entries| {
                    entries.iter().any(|entry| {
                        entry.starts_with(PREFIX)
                            || entry.starts_with("shell(")
                    })
                })
            })
        };
        has_in(&self.global) || self.project.as_ref().is_some_and(|(rules, _)| has_in(rules))
    }

    fn read(root: Option<&Path>) -> Result<Self> {
        Ok(Self {
            global: match path(None) {
                Ok(path) => read(&path)?,
                Err(_) => Rules::new(),
            },
            project: match root {
                Some(root) => Some((read(&path(Some(root))?)?, super::trusted(root)?)),
                None => None,
            },
        })
    }

    /// Strictest Deny/Ask rule naming `key`, ignoring every Allow rule.
    fn restricted(&self, key: &str) -> Option<Level> {
        let mut level: Option<Level> = None;
        for rules in std::iter::once(&self.global).chain(self.project.iter().map(|(rules, _)| rules)) {
            for candidate in [Level::Deny, Level::Ask] {
                if rules
                    .get(candidate.label())
                    .is_some_and(|entries| entries.iter().any(|entry| entry == key))
                {
                    level = Some(level.map_or(candidate, |current: Level| current.max(candidate)));
                }
            }
        }
        level
    }

    /// The level of `key`: the stricter of both files, except that an untrusted project
    /// never allows. A prefix key allows only when `plain`.
    fn level(&self, key: &str, plain: bool) -> Option<Level> {
        let global = lookup(&self.global, key);
        let level = match &self.project {
            None => global,
            Some((project, trusted)) => {
                let local = lookup(project, key);
                if local == Some(Level::Allow) && !trusted {
                    global
                } else {
                    global.max(local)
                }
            }
        };
        match level {
            Some(Level::Allow) if !plain && key.starts_with(PREFIX) => None,
            level => level,
        }
    }
}

pub(crate) fn remember(root: Option<&Path>, rule: &str) -> Result<()> {
    if resolve(root, rule)? > Some(Level::Allow) {
        return Err("A stricter rule now applies".into());
    }
    update(&path(None)?, Level::Allow, None, Some(rule), true)
}

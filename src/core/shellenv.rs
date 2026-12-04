//! Which variables of a shell to change, and how to undo it. Like direnv, but
//! lists such as PATH are edited entry by entry, so that the user's own changes
//! survive.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The environment pkg42 is responsible for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Wanted {
    /// Entries in front of colon-separated lists, first one first.
    pub lists: BTreeMap<String, Vec<String>>,
    pub vars: BTreeMap<String, String>,
    /// Changes whenever commands may have appeared or disappeared.
    pub stamp: String,
    /// What the user was told last.
    pub told: String,
}

/// What was done to this shell. Travels in a variable of that shell.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    lists: BTreeMap<String, Vec<String>>,
    /// Our value and the one it replaced.
    vars: BTreeMap<String, (String, Option<String>)>,
    pub stamp: String,
    pub told: String,
}

/// New values; `None` unsets.
pub type Changes = BTreeMap<String, Option<String>>;

fn split(v: &str) -> impl Iterator<Item = &str> {
    v.split(':').filter(|e| !e.is_empty())
}

/// Goes from what `old` did to what is wanted now.
pub fn transition(
    old: &State,
    wanted: &Wanted,
    get: impl Fn(&str) -> Option<String>,
) -> (Changes, State) {
    let mut next = BTreeMap::new();
    // Undo, in a scratch copy of the variables concerned.
    for (k, ours) in &old.lists {
        let Some(v) = get(k) else { continue };
        let mut ours = ours.clone();
        let rest: Vec<&str> = split(&v)
            .filter(|e| match ours.iter().position(|o| o == e) {
                // Once each: an entry the user has too stays.
                Some(i) => {
                    ours.swap_remove(i);
                    false
                }
                None => true,
            })
            .collect();
        next.insert(k.clone(), (!rest.is_empty()).then(|| rest.join(":")));
    }
    for (k, (ours, before)) in &old.vars {
        // A value the user has changed since belongs to the user.
        if get(k).as_ref() == Some(ours) {
            next.insert(k.clone(), before.clone());
        }
    }
    // Do.
    let mut state = State {
        stamp: wanted.stamp.clone(),
        told: wanted.told.clone(),
        ..State::default()
    };
    let now = |next: &BTreeMap<String, Option<String>>, k: &str| match next.get(k) {
        Some(v) => v.clone(),
        None => get(k),
    };
    for (k, add) in &wanted.lists {
        let v = now(&next, k).unwrap_or_default();
        let add: Vec<String> = add
            .iter()
            .filter(|a| !split(&v).any(|e| e == *a))
            .cloned()
            .collect();
        if add.is_empty() {
            continue;
        }
        let all: Vec<&str> = add.iter().map(String::as_str).chain(split(&v)).collect();
        next.insert(k.clone(), Some(all.join(":")));
        state.lists.insert(k.clone(), add);
    }
    for (k, v) in &wanted.vars {
        if wanted.lists.contains_key(k) {
            continue;
        }
        // Set before and changed by hand since: leave it alone.
        if let Some(known) = old.vars.get(k).filter(|(ours, _)| ours == v)
            && get(k).as_ref() != Some(v)
        {
            state.vars.insert(k.clone(), known.clone());
            continue;
        }
        let before = now(&next, k);
        next.insert(k.clone(), Some(v.clone()));
        state.vars.insert(k.clone(), (v.clone(), before));
    }
    let changes = next.into_iter().filter(|(k, v)| get(k) != *v).collect();
    (changes, state)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shell {
    Zsh,
    Bash,
    Fish,
}

impl Shell {
    pub fn parse(s: &str) -> Option<Self> {
        match s.rsplit('/').next()?.trim_start_matches('-') {
            "zsh" => Some(Self::Zsh),
            "bash" | "sh" => Some(Self::Bash),
            "fish" => Some(Self::Fish),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Zsh => "zsh",
            Self::Bash => "bash",
            Self::Fish => "fish",
        }
    }

    pub fn quote(self, s: &str) -> String {
        match self {
            Self::Fish => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")),
            _ => format!("'{}'", s.replace('\'', "'\\''")),
        }
    }

    fn assign(self, k: &str, v: Option<&str>) -> String {
        match (self, v) {
            // PATH is a list in fish.
            (Self::Fish, Some(v)) if k == "PATH" => {
                let v: Vec<String> = split(v).map(|e| self.quote(e)).collect();
                format!("set -gx PATH {};", v.join(" "))
            }
            (Self::Fish, Some(v)) => format!("set -gx {k} {};", self.quote(v)),
            (Self::Fish, None) => format!("set -e {k};"),
            (_, Some(v)) => format!("export {k}={};", self.quote(v)),
            (_, None) => format!("unset {k};"),
        }
    }

    /// Code that applies `changes`.
    pub fn apply(self, changes: &Changes, rehash: bool) -> String {
        let mut s: String = changes
            .iter()
            .filter(|(k, _)| is_name(k))
            .map(|(k, v)| self.assign(k, v.as_deref()) + "\n")
            .collect();
        if rehash && self != Self::Fish {
            s += "hash -r;\n";
        }
        s
    }

    /// Code for the shell's startup file. `exe` is the command to run; Tab
    /// completion is registered only with `completion`.
    pub fn hook(self, exe: &str, completion: bool) -> String {
        let q = self.quote(exe);
        let run = format!("{q} export {}", self.name());
        let hook = self.prompt_hook(&q, &run);
        let complete = if completion {
            self.completion(&q)
        } else {
            String::new()
        };
        format!("{hook}{complete}{}", "_pkg42_hook\n")
    }

    /// Code that replaces an interactive shell outside the view by the same
    /// shell (`shell`, a path) in it: `exe shell -- shell`. The new shell
    /// counts itself in SHLVL again after `exec` took one off: the level stays.
    pub fn enter(self, exe: &str, shell: &str) -> String {
        let (q, s) = (self.quote(exe), self.quote(shell));
        let run = format!("{q} shell -- {s}");
        // Not under `-c` (a script). `pkg env` saw a terminal already.
        let (when, login) = match self {
            Self::Zsh => (
                "[[ -o interactive && -z ${ZSH_EXECUTION_STRING-} ]]",
                "[[ -o login ]]",
            ),
            Self::Bash => (
                "[[ $- == *i* && -z ${BASH_EXECUTION_STRING-} ]]",
                "shopt -q login_shell",
            ),
            Self::Fish => ("status is-interactive", "status is-login"),
        };
        // All three lower SHLVL by one for `exec`.
        match self {
            // At the first prompt: in `pkg env fish | source` the terminal
            // belongs to that pipeline, and a shell started from inside it
            // could not read the terminal and would exit at once.
            Self::Fish => format!(
                "if {when}\n\
                 \x20 function _pkg42_enter --on-event fish_prompt\n\
                 \x20   functions -e _pkg42_enter\n\
                 \x20   set -gx PKG42_ENTERED 1\n\
                 \x20   {login}; and exec {run} -l\n\
                 \x20   exec {run}\n\
                 \x20 end\n\
                 end\n"
            ),
            _ => format!(
                "if {when}; then\n\
                 \x20 export PKG42_ENTERED=1\n\
                 \x20 {login} && exec {run} -l\n\
                 \x20 exec {run}\n\
                 fi\n"
            ),
        }
    }

    fn prompt_hook(self, q: &str, run: &str) -> String {
        match self {
            Self::Zsh => format!(
                "_pkg42_hook() {{\n\
                 \x20 [[ -x {q} ]] && eval \"$({run})\"\n\
                 \x20 # compinit runs after this file, so completion is set up at the first prompt.\n\
                 \x20 # Without ours, zsh would complete `pkg` as Solaris's, running `pkg -R`.\n\
                 \x20 if (( ! ${{+_pkg42_compdef}} && $+functions[compdef] )); then\n\
                 \x20   if (( $+functions[_pkg42] )); then compdef _pkg42 pkg; else compdef -d pkg; fi\n\
                 \x20   _pkg42_compdef=1\n\
                 \x20 fi\n\
                 }}\n\
                 autoload -Uz add-zsh-hook\n\
                 add-zsh-hook precmd _pkg42_hook\n\
                 add-zsh-hook chpwd _pkg42_hook\n"
            ),
            Self::Bash => format!(
                "_pkg42_hook() {{ local s=$?; [ -x {q} ] && eval \"$({run})\"; return $s; }}\n\
                 case \";${{PROMPT_COMMAND[*]-}};\" in *_pkg42_hook*) ;;\n\
                 *) PROMPT_COMMAND=\"_pkg42_hook${{PROMPT_COMMAND:+;$PROMPT_COMMAND}}\" ;; esac\n"
            ),
            Self::Fish => format!(
                "function _pkg42_hook --on-event fish_prompt --on-variable PWD\n\
                 test -x {q}; and {run} | source\n\
                 end\n"
            ),
        }
    }

    fn completion(self, q: &str) -> String {
        match self {
            Self::Zsh => format!(
                "_pkg42() {{\n\
                 \x20 local -a w d n; local l\n\
                 \x20 for l in \"${{(@f)$({q} complete -- \"${{(@)words[2,CURRENT]}}\" 2>/dev/null)}}\"; do\n\
                 \x20   [[ -z $l ]] && continue\n\
                 \x20   if [[ $l == *[#/] ]]; then n+=(\"$l\")\n\
                 \x20   else w+=(\"${{l%%$'\\t'*}}\"); d+=(\"${{l/$'\\t'/  -- }}\"); fi\n\
                 \x20 done\n\
                 \x20 (( $#w )) && compadd -l -d d -a w\n\
                 \x20 (( $#n )) && compadd -S '' -a n\n\
                 }}\n"
            ),
            Self::Bash => format!(
                "_pkg42_complete() {{\n\
                 \x20 local IFS=$'\\n' l; COMPREPLY=()\n\
                 \x20 for l in $({q} complete -- \"${{COMP_WORDS[@]:1:COMP_CWORD}}\" 2>/dev/null); do\n\
                 \x20   COMPREPLY+=(\"${{l%%$'\\t'*}}\")\n\
                 \x20 done\n\
                 \x20 if [[ ${{#COMPREPLY[@]}} = 1 && ${{COMPREPLY[0]}} == *[#/] ]]; then compopt -o nospace; fi\n\
                 }}\n\
                 complete -F _pkg42_complete pkg\n"
            ),
            Self::Fish => format!(
                "complete -c pkg -f -a '({q} complete -- (commandline -opc)[2..-1] (commandline -ct))'\n"
            ),
        }
    }
}

/// Can every shell assign to it?
pub fn is_name(k: &str) -> bool {
    !k.is_empty()
        && !k.starts_with(|c: char| c.is_ascii_digit())
        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entering_the_view_is_one_exec() {
        for sh in [Shell::Zsh, Shell::Bash, Shell::Fish] {
            let code = sh.enter("/h/pkg", "/usr/bin/it's");
            let run = format!("exec '/h/pkg' shell -- {}", sh.quote("/usr/bin/it's"));
            assert!(code.contains(&format!("{run} -l\n")), "{code}");
            assert!(code.contains(&format!("{run}\n")), "{code}");
            assert!(code.contains("PKG42_ENTERED"), "{code}");
        }
    }

    type Env = BTreeMap<String, String>;

    fn env(v: &[(&str, &str)]) -> Env {
        v.iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    }

    fn wanted(path: &[&str], vars: &[(&str, &str)]) -> Wanted {
        Wanted {
            lists: [(
                "PATH".to_owned(),
                path.iter().map(|s| (*s).into()).collect(),
            )]
            .into(),
            vars: env(vars),
            ..Wanted::default()
        }
    }

    fn go(e: &mut Env, s: &State, w: &Wanted) -> State {
        let (c, s) = transition(s, w, |k| e.get(k).cloned());
        for (k, v) in c {
            match v {
                Some(v) => e.insert(k, v),
                None => e.remove(&k),
            };
        }
        s
    }

    #[test]
    fn enters_and_leaves_without_a_trace() {
        let start = env(&[("PATH", "/bin:/usr/bin"), ("CC", "cc")]);
        let mut e = start.clone();
        let s = go(
            &mut e,
            &State::default(),
            &wanted(&["/a", "/b"], &[("CC", "gcc"), ("X", "1")]),
        );
        assert_eq!(
            e,
            env(&[("PATH", "/a:/b:/bin:/usr/bin"), ("CC", "gcc"), ("X", "1")])
        );
        let s = go(&mut e, &s, &wanted(&["/b"], &[]));
        assert_eq!(e, env(&[("PATH", "/b:/bin:/usr/bin"), ("CC", "cc")]));
        go(&mut e, &s, &Wanted::default());
        assert_eq!(e, start);
    }

    #[test]
    fn users_changes_survive() {
        let mut e = env(&[("PATH", "/bin")]);
        let s = go(&mut e, &State::default(), &wanted(&["/a"], &[("X", "1")]));
        e.insert("PATH".into(), "/mine:/a:/bin:/last".into());
        e.insert("X".into(), "2".into());
        go(&mut e, &s, &Wanted::default());
        assert_eq!(e, env(&[("PATH", "/mine:/bin:/last"), ("X", "2")]));
    }

    #[test]
    fn variables_changed_by_hand_are_left_alone() {
        let mut e = env(&[("X", "0")]);
        let w = wanted(&[], &[("X", "1")]);
        let s = go(&mut e, &State::default(), &w);
        e.insert("X".into(), "2".into());
        let s = go(&mut e, &s, &w);
        let s = go(&mut e, &s, &w);
        assert_eq!(e["X"], "2");
        let s = go(&mut e, &s, &wanted(&[], &[("X", "3")]));
        assert_eq!(e["X"], "3");
        go(&mut e, &s, &Wanted::default());
        assert_eq!(e["X"], "2");
    }

    #[test]
    fn entries_that_were_there_stay() {
        let mut e = env(&[("PATH", "/a:/bin")]);
        let s = go(&mut e, &State::default(), &wanted(&["/a"], &[]));
        assert_eq!(e["PATH"], "/a:/bin");
        go(&mut e, &s, &Wanted::default());
        assert_eq!(e["PATH"], "/a:/bin");
    }

    #[test]
    fn nothing_changes_twice() {
        let mut e = env(&[("PATH", "/bin")]);
        let w = wanted(&["/a"], &[("X", "1")]);
        let s = go(&mut e, &State::default(), &w);
        let (c, t) = transition(&s, &w, |k| e.get(k).cloned());
        assert!(c.is_empty());
        assert_eq!(s, t);
    }

    #[test]
    fn values_are_quoted() {
        let c: Changes = [
            ("A".to_owned(), Some("it's $x `y`\n".to_owned())),
            ("B".to_owned(), None),
            ("bad;rm".to_owned(), Some("x".to_owned())),
        ]
        .into();
        assert_eq!(
            Shell::Zsh.apply(&c, true),
            "export A='it'\\''s $x `y`\n';\nunset B;\nhash -r;\n"
        );
        assert_eq!(
            Shell::Fish.apply(&c, true),
            "set -gx A 'it\\'s $x `y`\n';\nset -e B;\n"
        );
        assert_eq!(Shell::parse("-zsh"), Some(Shell::Zsh));
        assert_eq!(Shell::parse("/usr/bin/fish"), Some(Shell::Fish));
        assert_eq!(Shell::parse("nu"), None);
    }
}

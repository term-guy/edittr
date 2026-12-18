//! Git remotes: list, add, edit (name, fetch and push URL) and remove.

use super::run;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    pub url: String,
    /// A separate push URL; `None` pushes to `url`.
    pub push_url: Option<String>,
}

/// The configured remotes, in config order. Read from the config rather than `git remote -v`,
/// which shows URLs after `insteadOf` rewriting: saving those would replace what the user wrote.
pub fn list(repo: &Path) -> Result<Vec<Remote>, String> {
    match run(repo, &["config", "--get-regexp", r"^remote\..*\.(url|pushurl)$"]) {
        Ok(out) => Ok(parse(&out)),
        // Exit status 1 without a message: nothing matched.
        Err(e) if e.is_empty() => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

fn parse(config: &str) -> Vec<Remote> {
    let mut remotes: Vec<Remote> = Vec::new();
    for line in config.lines() {
        let Some((key, value)) = line.split_once(' ') else { continue };
        let Some(rest) = key.strip_prefix("remote.") else { continue };
        // Remote names may contain dots: the variable is the last component.
        let (name, push) = if let Some(name) = rest.strip_suffix(".pushurl") {
            (name, true)
        } else if let Some(name) = rest.strip_suffix(".url") {
            (name, false)
        } else {
            continue;
        };
        let index = match remotes.iter().position(|r| r.name == name) {
            Some(i) => i,
            None => {
                remotes.push(Remote {
                    name: name.to_string(),
                    url: String::new(),
                    push_url: None,
                });
                remotes.len() - 1
            }
        };
        let remote = &mut remotes[index];
        // Only the first of several URLs is shown and edited (git uses the first to fetch).
        if push {
            remote.push_url.get_or_insert_with(|| value.to_string());
        } else if remote.url.is_empty() {
            remote.url = value.to_string();
        }
    }
    remotes
}

/// A problem with a name or URL the user typed, before git is asked.
pub fn validate(name: &str, url: &str) -> Result<(), String> {
    if name.is_empty() {
        Err("Enter a remote name".into())
    } else if name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        Err("A remote name can't contain spaces".into())
    } else if name.starts_with('-') {
        Err("A remote name can't start with '-'".into())
    } else if url.is_empty() {
        Err("Enter a URL".into())
    } else {
        Ok(())
    }
}

pub fn add(repo: &Path, name: &str, url: &str) -> Result<String, String> {
    validate(name, url)?;
    run(repo, &["remote", "add", "--", name, url])?;
    Ok(format!("Added remote {name}"))
}

pub fn remove(repo: &Path, name: &str) -> Result<String, String> {
    run(repo, &["remote", "remove", "--", name])?;
    Ok(format!("Removed remote {name}"))
}

/// Applies the differences between `old` and `new`: rename, then the URLs of the new name.
/// An empty push URL, or one equal to the fetch URL, pushes to the fetch URL.
pub fn update(repo: &Path, old: &Remote, new: &Remote) -> Result<String, String> {
    validate(&new.name, &new.url)?;
    if new.name != old.name {
        run(repo, &["remote", "rename", "--", &old.name, &new.name])?;
    }
    let name = new.name.as_str();
    if new.url != old.url {
        run(repo, &["remote", "set-url", "--", name, &new.url])?;
    }
    let push = new.push_url.as_deref().filter(|p| !p.is_empty() && *p != new.url);
    if push != old.push_url.as_deref() {
        match push {
            Some(push) => {
                run(repo, &["remote", "set-url", "--push", "--", name, push])?;
            }
            None => {
                run(repo, &["config", "--unset-all", &format!("remote.{name}.pushurl")])?;
            }
        }
    }
    Ok(format!("Updated remote {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(name: &str, url: &str, push_url: Option<&str>) -> Remote {
        Remote {
            name: name.into(),
            url: url.into(),
            push_url: push_url.map(Into::into),
        }
    }

    #[test]
    fn parses_names_with_dots_and_push_urls() {
        let config = "remote.origin.url https://a/b.git\nremote.my.fork.url git@x:y.git\nremote.origin.pushurl ssh://p\nremote.origin.pushurl ssh://q\nremote.origin.url https://second\n";
        assert_eq!(
            parse(config),
            vec![
                remote("origin", "https://a/b.git", Some("ssh://p")),
                remote("my.fork", "git@x:y.git", None)
            ]
        );
    }

    #[test]
    fn rejects_bad_names() {
        assert!(validate("", "u").is_err());
        assert!(validate("a b", "u").is_err());
        assert!(validate("-x", "u").is_err());
        assert!(validate("origin", "").is_err());
        assert!(validate("my.fork", "u").is_ok());
    }

    #[test]
    fn edits_a_real_repository() {
        let dir = std::env::temp_dir().join(format!("edittr-remotes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        run(&dir, &["init", "-q"]).unwrap();
        assert_eq!(list(&dir).unwrap(), vec![]);

        add(&dir, "origin", "https://a/b.git").unwrap();
        let old = list(&dir).unwrap().remove(0);
        let new = remote("upstream", "https://c/d.git", Some("ssh://push"));
        update(&dir, &old, &new).unwrap();
        assert_eq!(list(&dir).unwrap(), vec![new.clone()]);

        // Clearing the push URL (or making it the fetch URL) removes it.
        let cleared = remote("upstream", "https://c/d.git", Some("https://c/d.git"));
        update(&dir, &new, &cleared).unwrap();
        assert_eq!(list(&dir).unwrap(), vec![remote("upstream", "https://c/d.git", None)]);

        // A URL that looks like an option stays a URL.
        add(&dir, "odd", "--upload-pack=x").unwrap();
        assert_eq!(list(&dir).unwrap()[1].url, "--upload-pack=x");

        remove(&dir, "upstream").unwrap();
        remove(&dir, "odd").unwrap();
        assert_eq!(list(&dir).unwrap(), vec![]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

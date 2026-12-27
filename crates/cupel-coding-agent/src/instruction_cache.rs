//! Session snapshots of project instructions, the skill catalog, and linked guides.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{self, Path, PathBuf};
use std::sync::Arc;

use pulldown_cmark::{Event, Options, Parser, Tag};

use crate::resources::{self, ContextFile};
use crate::skills::Skill;

// Automatically loaded guides are bounded independently of read's output pagination.
const MAX_GUIDE_BYTES: u64 = 1024 * 1024;

pub(crate) struct InstructionCache {
    roots: Vec<PathBuf>,
    aliases: HashMap<PathBuf, PathBuf>,
    files: HashMap<PathBuf, Arc<str>>,
    skills: HashMap<PathBuf, Skill>,
}

pub(crate) struct InstructionRead {
    pub content: Arc<str>,
    pub skill_name: Option<String>,
    pub warnings: Vec<String>,
}

impl InstructionCache {
    pub(crate) async fn load(
        roots: &[PathBuf],
        skills: &[Skill],
    ) -> (Self, Vec<ContextFile>, Vec<String>) {
        let mut cache = Self {
            roots: roots
                .iter()
                .filter_map(|root| fs::canonicalize(root).ok())
                .collect(),
            aliases: HashMap::new(),
            files: HashMap::new(),
            skills: HashMap::new(),
        };
        for skill in skills {
            let Some(declared_path) = skill.local_path() else {
                continue;
            };
            let alias = PathBuf::from(declared_path);
            if let Ok(path) = fs::canonicalize(&alias) {
                cache.aliases.insert(alias, path.clone());
                cache.skills.insert(path, skill.clone());
            }
        }
        let context = resources::load_context_files_with(roots, |path| cache.load_context(path));
        let mut warnings = Vec::new();
        for file in &context {
            warnings.extend(cache.load_guides(&file.path, &file.content).await);
        }
        (cache, context, warnings)
    }

    fn load_context(&mut self, alias: &Path) -> io::Result<String> {
        let alias = path::absolute(alias)?;
        let path = fs::canonicalize(&alias)?;
        let content = match self.files.get(&path) {
            Some(content) => content.to_string(),
            None => {
                let content = fs::read_to_string(&path)?;
                self.files.insert(path.clone(), Arc::from(content.as_str()));
                content
            }
        };
        self.aliases.insert(alias, path);
        Ok(content)
    }

    /// Preserve the identity of a known path even if it is removed or retargeted.
    pub(crate) fn source_path(&self, requested: &Path) -> Option<PathBuf> {
        let alias = path::absolute(requested).ok()?;
        if self.files.contains_key(&alias) || self.skills.contains_key(&alias) {
            return Some(alias);
        }
        self.aliases.get(&alias).cloned()
    }

    /// Caller holds the session cache lock so concurrent skill reads share the first load.
    pub(crate) async fn read(&mut self, path: &Path) -> io::Result<Option<InstructionRead>> {
        let skill = self.skills.get(path);
        if let Some(content) = self.files.get(path) {
            return Ok(Some(InstructionRead {
                content: Arc::clone(content),
                skill_name: skill.map(|skill| skill.name.clone()),
                warnings: Vec::new(),
            }));
        }
        let Some(skill) = skill else { return Ok(None) };
        let name = skill.name.clone();
        let Some(declared_path) = skill.local_path() else {
            return Ok(None);
        };
        let declared_path = PathBuf::from(declared_path);
        let content: Arc<str> = tokio::fs::read_to_string(path).await?.into();
        let warnings = self.load_guides(&declared_path, &content).await;
        self.files.insert(path.to_path_buf(), Arc::clone(&content));
        Ok(Some(InstructionRead {
            content,
            skill_name: Some(name),
            warnings,
        }))
    }

    pub(crate) async fn read_registered_skill(
        &mut self,
        requested: &Path,
        source: &Path,
    ) -> io::Result<InstructionRead> {
        let registered = self
            .skills
            .get(source)
            .and_then(Skill::local_path)
            .is_some_and(|path| Path::new(path) == requested);
        if !registered || !self.roots.iter().any(|root| source.starts_with(root)) {
            return Err(io::Error::other("not a registered skill snapshot"));
        }
        if !self.files.contains_key(source) {
            let path = source.to_owned();
            let content = tokio::task::spawn_blocking(move || read_pinned_skill(&path)).await??;
            let warnings = self.load_guides(requested, &content).await;
            let content: Arc<str> = content.into();
            self.files.insert(source.to_owned(), Arc::clone(&content));
            return Ok(InstructionRead {
                content,
                warnings,
                skill_name: self.skills.get(source).map(|skill| skill.name.clone()),
            });
        }
        self.read(source)
            .await?
            .ok_or_else(|| io::Error::other("registered skill snapshot unavailable"))
    }

    async fn load_guides(&mut self, declaring_path: &Path, content: &str) -> Vec<String> {
        let paths: Vec<_> = Parser::new_ext(content, Options::ENABLE_YAML_STYLE_METADATA_BLOCKS)
            .filter_map(|event| match event {
                Event::Start(Tag::Link { dest_url, .. }) => guide_path(declaring_path, &dest_url),
                _ => None,
            })
            .collect();
        let mut warnings = Vec::new();
        for path in paths {
            if let Err(error) = self.load_guide(&path).await {
                warnings.push(format!(
                    "Could not cache instruction guide {}: {error}",
                    path.display()
                ));
            }
        }
        warnings
    }

    async fn load_guide(&mut self, path: &Path) -> io::Result<()> {
        if self.source_path(path).is_some() {
            return Ok(());
        }
        let alias = path::absolute(path)?;
        let path = tokio::fs::canonicalize(&alias).await?;
        if !self.roots.iter().any(|root| path.starts_with(root)) {
            return Err(io::Error::other("outside the project and Cupel home"));
        }
        // A link to a skill is not a guide and must not activate it.
        if self.skills.contains_key(&path) || is_skill_path(&path) {
            return Ok(());
        }
        if !self.files.contains_key(&path) {
            use tokio::io::AsyncReadExt as _;

            if !tokio::fs::metadata(&path).await?.is_file() {
                return Err(io::Error::other("not a regular file"));
            }
            let mut content = String::new();
            tokio::fs::File::open(&path)
                .await?
                .take(MAX_GUIDE_BYTES + 1)
                .read_to_string(&mut content)
                .await?;
            if content.len() as u64 > MAX_GUIDE_BYTES {
                return Err(io::Error::other("exceeds the 1 MiB guide limit"));
            }
            self.files.insert(path.clone(), content.into());
        }
        self.aliases.insert(alias, path);
        Ok(())
    }
}

fn read_pinned_skill(path: &Path) -> io::Result<String> {
    use std::io::Read as _;
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags, open, openat};
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("skill has no directory"))?;
        let mut dir = open(
            "/",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        for component in parent.components() {
            match component {
                path::Component::RootDir => (),
                path::Component::Normal(name) => {
                    dir = openat(
                        &dir,
                        name,
                        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                        Mode::empty(),
                    )?;
                }
                _ => return Err(io::Error::other("invalid registered skill path")),
            }
        }
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("skill has no name"))?;
        fs::File::from(openat(
            &dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?)
    };
    #[cfg(not(unix))]
    let file = {
        if fs::canonicalize(path)? != path || !fs::metadata(path)?.is_file() {
            return Err(io::Error::other("registered skill path changed"));
        }
        fs::File::open(path)?
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular skill file"));
    }
    let mut text = String::new();
    file.take(MAX_GUIDE_BYTES + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MAX_GUIDE_BYTES {
        return Err(io::Error::other("skill snapshot exceeds 1 MiB"));
    }
    Ok(text)
}

fn guide_path(declaring_path: &Path, destination: &str) -> Option<PathBuf> {
    let destination = destination.split(['#', '?']).next()?;
    let decoded = percent_encoding::percent_decode_str(destination)
        .decode_utf8()
        .ok()?;
    let path = Path::new(decoded.as_ref());
    if path.is_absolute() || decoded.contains([':', '\\']) || is_skill_path(path) {
        return None;
    }
    let extension = path.extension()?.to_str()?;
    let parent = declaring_path.parent()?;
    (extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown"))
        .then(|| parent.join(path))
}

fn is_skill_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("SKILL.md"))
}

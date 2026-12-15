use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    io::{Cursor, Read},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::Instant,
};

use annotate_snippets::{AnnotationKind, Group, Level, renderer::DecorStyle};
use anyhow::{Context, Result, anyhow, bail};
use log::{info, trace, warn};
use parking_lot::Mutex;
use regex::Regex;
use walkdir::WalkDir;
use zip::ZipArchive;

use crate::{
    HyperspaceState, Mod, ModSource, OpenModHandle, SharedState,
    cache::CACHE,
    hyperspace,
    lua::{
        LuaContext, ModLuaRuntime,
        io::{LuaDirectoryFS, LuaFS, LuaVfsFS},
    },
    util::{concat_into_box, convert_lf_to_crlf},
    validate::{Diagnostics, OptionExt},
    vfs::{Vfs, VfsPkgArchive, VfsTree, VfsZipArchive, VirtualFile, path_tree},
    xmltree::{self, SimpleTreeBuilder, SimpleTreeEmitter, dom::DomTreeEmitter, emitter::TreeEmitter},
};

// from: https://github.com/Vhati/Slipstream-Mod-Manager/blob/85cad4ffbef8583d908b189204d7d22a26be43f8/src/main/java/net/vhati/modmanager/core/ModUtilities.java#L267
static WRAPPER_TAG_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(<[?]xml [^>]*?[?]>\n*)|(</?FTL>)").unwrap());
static IGNORED_FILES_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[.]DS_Store$|(^|/)thumbs[.]db$|(^|/)[.]dropbox$|^~|~$|(^|/)#.+#$").unwrap());
static KNOWN_TOP_LEVEL_DIRS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(audio|data|fonts|img)/").unwrap());

#[derive(Debug)]
pub enum ApplyStage {
    Downloading {
        is_patch: bool,
        // Hyperspace version or patch source version
        version: Option<String>,
        progress: Option<(u64, u64)>,
    },
    InstallingHyperspace,
    Preparing,
    Mod {
        mod_name: String,
        file_idx: usize,
        files_total: usize,
    },
    Packing {
        file_idx: usize,
        files_total: usize,
    },
}

pub fn unwrap_xml_text(xml_text: &str) -> Cow<'_, str> {
    WRAPPER_TAG_REGEX.replace_all(xml_text, "")
}

fn unwrap_rewrap_single<E, TE: TreeEmitter>(
    lower: &str,
    parse: impl FnOnce(&str) -> Result<Option<E>>,
    emitter: &TE,
    combine: impl for<'a> FnOnce(&'a mut E) -> Result<TE::Element<'a>>,
) -> Result<String> {
    // FIXME: this can be made quicker
    let had_ftl_root = WRAPPER_TAG_REGEX.captures_iter(lower).any(|x| x.get(2).is_some());
    let lower_without_root = unwrap_xml_text(lower);

    let lower_wrapped = format!("<FTL>{lower_without_root}</FTL>");

    let mut lower_parsed = parse(&lower_wrapped)
        .context("Could not parse XML document")?
        .ok_or_else(|| anyhow!("XML document does not contain a root element"))?;

    let element = combine(&mut lower_parsed)?;

    Ok({
        let mut writer = speedy_xml::writer::Writer::new(Cursor::new(Vec::new()));

        if had_ftl_root {
            xmltree::emitter::write_element(&mut writer, emitter, &element).context("Failed to write patched XML")?;
        } else {
            xmltree::emitter::write_element_children(&mut writer, emitter, &element)
                .context("Failed to write patched XML")?;
        }

        String::from_utf8(writer.finish()?.into_inner())?
    })
}

fn raw_append_xml(lower: &str, upper: &str) -> String {
    // FIXME: this can be made quicker
    let had_ftl_root = WRAPPER_TAG_REGEX.captures_iter(lower).any(|x| x.get(2).is_some());
    let lower_without_root = unwrap_xml_text(lower);
    let upper_without_root = unwrap_xml_text(upper);

    const XML_DECLARATION: &str = concat!(r#"<?xml version="1.0" encoding="utf-8"?>"#, "\n");
    const SEPARATOR: &str = concat!("\n\n<!-- Appended by ftlman ", env!("CARGO_PKG_VERSION"), " -->\n\n");
    const WRAPPER_OPEN: &str = "<FTL>\n";
    const WRAPPER_CLOSE: &str = "</FTL>\n";

    let wrapper_len = if had_ftl_root {
        WRAPPER_OPEN.len() + WRAPPER_CLOSE.len()
    } else {
        0
    };

    let capacity =
        XML_DECLARATION.len() + wrapper_len + lower_without_root.len() + SEPARATOR.len() + upper_without_root.len() + 1;
    let mut result = String::with_capacity(capacity);

    result.push_str(XML_DECLARATION);
    if had_ftl_root {
        result.push_str(WRAPPER_OPEN);
    }
    result.push_str(&lower_without_root);
    result.push_str(SEPARATOR);
    result.push_str(&upper_without_root);
    result.push('\n');
    if had_ftl_root {
        result.push_str(WRAPPER_CLOSE);
    }

    debug_assert_eq!(result.len(), capacity);

    result
}

fn unwrap_rewrap_xml(
    lower: &str,
    upper: &str,
    combine: impl FnOnce(&mut xmltree::Element, &str) -> Result<()>,
) -> Result<String> {
    let upper_without_root = unwrap_xml_text(upper);

    unwrap_rewrap_single(
        lower,
        |text| xmltree::builder::parse(&mut SimpleTreeBuilder, text).map_err(Into::into),
        &SimpleTreeEmitter,
        |lower| {
            combine(lower, &upper_without_root)?;
            Ok(lower)
        },
    )
}

fn read_exact_n(reader: &mut impl Read, buf: &mut [u8]) -> Result<(), (usize, std::io::Error)> {
    let mut nread = 0;

    while nread < buf.len() {
        let nread_now = match reader.read(&mut buf[nread..]) {
            Ok(0) => {
                return Err((nread, std::io::Error::from(std::io::ErrorKind::UnexpectedEof)));
            }
            Ok(n) => n,
            Err(e) => return Err((nread, e)),
        };

        nread += nread_now;
    }

    Ok(())
}

// Some modders helpfully save their files as UTF-16 or with a UTF-8 BOM
// TODO: This could be made a reader instead, probably won't change performance though.
fn read_encoded_text(mut reader: impl Read) -> Result<String> {
    let mut peek = [0; 2];
    match read_exact_n(&mut reader, &mut peek) {
        Err((nread, err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            return String::from_utf8(peek[..nread].to_vec()).map_err(Into::into);
        }
        Err((_, err)) => return Err(err.into()),
        Ok(()) => (),
    };

    if &peek == b"\xFF\xFE" {
        trace!("Transcoding UTF-16 LE file into UTF-8");
        let mut tmp = Vec::new();
        reader.read_to_end(&mut tmp)?;
        Ok(String::from_utf16le(&tmp)?)
    } else if &peek == b"\xFE\xFF" {
        trace!("Transcoding UTF-16 BE file into UTF-8");
        let mut tmp = Vec::new();
        reader.read_to_end(&mut tmp)?;
        Ok(String::from_utf16be(&tmp)?)
    } else {
        let mut result;

        if &peek == b"\xEF\xBB" {
            if reader.read(&mut peek[..1])? == 0 {
                // Technically, at this point we know this is invalid UTF-8 because
                // this is an incomplete three byte sequence, but use from_utf8 for
                // the standard error message
                return String::from_utf8(vec![0xEF, 0xBB]).map_err(Into::into);
            }

            if peek[0] != b'\xBF' {
                result = String::from_utf8(vec![0xEF, 0xBB, peek[0]])?
            } else {
                result = String::new();
            };
        } else {
            result = String::from_utf8(peek.to_vec())?;
        }

        reader.read_to_string(&mut result)?;

        Ok(result)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XmlAppendType {
    Append,
    RawAppend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendType {
    Xml(XmlAppendType),
    LuaAppend,
}

impl AppendType {
    pub fn from_filename(name: &str) -> Option<(&str, AppendType)> {
        const APPEND_SUFFIXES: &[(&str, AppendType)] = &[
            (".xml.append", AppendType::Xml(XmlAppendType::Append)),
            (".append.xml", AppendType::Xml(XmlAppendType::Append)),
            (".rawappend.xml", AppendType::Xml(XmlAppendType::RawAppend)),
            (".xml.rawappend", AppendType::Xml(XmlAppendType::RawAppend)),
            (".append.lua", AppendType::LuaAppend),
        ];

        APPEND_SUFFIXES
            .iter()
            .find_map(|x| name.strip_suffix(x.0).map(|stem| (stem, x.1)))
    }
}

pub fn apply_one_xml(
    document: &str,
    patch: &str,
    kind: XmlAppendType,
    // TODO: This is kinda hacky, to allow for keeping the regex based unwrapping approach.
    //       It can be cleaned up by getting rid of it, but that is a backwards compatibilty risk.
    diag: Option<(&mut Diagnostics<'_>, Option<Box<str>>)>,
) -> Result<String> {
    Ok(match kind {
        XmlAppendType::Append => unwrap_rewrap_xml(document, patch, |lower, upper| {
            let mut script = crate::append::Script::new();
            let mut file_diag = if let Some((diag, filename)) = diag {
                Some(diag.file_cloned(upper, filename))
            } else {
                None
            };

            file_diag.with_mut(|builder| {
                crate::validate::xml::validate_xml(
                    upper,
                    speedy_xml::reader::Options::default()
                        .allow_top_level_text(true)
                        .allow_unmatched_closing_tags(true)
                        .allow_unclosed_tags(true),
                    builder,
                );
            });

            match crate::append::parse(&mut script, upper, file_diag.as_mut()) {
                Ok(()) => (),
                Err(crate::append::ParseError::Xml(error)) => {
                    // This should've already been reported by `validate_xml`.
                    return Err(error).context("Could not parse XML append document");
                }
                Err(crate::append::ParseError::AlreadyReported) => {
                    // Continue on to execution, the Script may contain Error nodes at this point
                    // which the patcher will abort on. This is done for backwards compatibility because
                    // Slipstream evaluated scripts eagerly and therefore would not report errors it didn't
                    // get to.
                }
            }

            match crate::append::patch(lower, &script) {
                Ok(()) => Ok(()),
                Err(error) => {
                    match error {
                        crate::append::PatchError::Panic(panic) => {
                            file_diag.with_mut(|builder| {
                                let title = Level::ERROR.primary_title("find tag panicked");
                                if let Some((message, message_span)) = &panic.message {
                                    builder.message(
                                        title,
                                        [
                                            AnnotationKind::Primary
                                                .span(message_span.clone())
                                                .label(message.to_string()),
                                            AnnotationKind::Context.span(panic.start_tag_span.clone()).label(
                                                "panic triggered because this find tag didn't match any elements",
                                            ),
                                        ],
                                    )
                                } else {
                                    builder.message(
                                        title,
                                        [AnnotationKind::Primary
                                            .span(panic.start_tag_span.clone())
                                            .label("this find tag didn't match any elements")],
                                    )
                                };
                            });
                        }
                        crate::append::PatchError::AlreadyReported => (),
                    }

                    Err(anyhow!("Failed to apply append script"))
                }
            }
        })?,
        XmlAppendType::RawAppend => raw_append_xml(document, patch),
    })
}

pub fn apply_one_lua(
    document: &str,
    patch: &str,
    chunk_name: &str,
    meta_path: Option<&str>,
    runtime: &ModLuaRuntime,
) -> Result<String> {
    unwrap_rewrap_single(
        document,
        |text| {
            runtime
                .arena()
                .mutate(|mc, roots| match xmltree::dom::Element::parse(mc, text) {
                    Ok(Some(element)) => Ok(Some(roots.stash(mc, element))),
                    Ok(None) => Ok(None),
                    Err(e) => Err(e),
                })
                .map_err(Into::into)
        },
        &DomTreeEmitter,
        |lower| {
            let mut context = LuaContext {
                document_root: Some(lower.clone()),
                print_arena_stats: false,
            };
            runtime.run(patch, chunk_name, meta_path, &mut context)?;
            // SAFETY: This pointer will only be *read* by the emitter.
            Ok(unsafe { *lower.as_ptr() })
        },
    )
}

fn log_diagnostic_messages(messages: &[Group<'_>]) {
    let renderer = annotate_snippets::Renderer::styled().decor_style(DecorStyle::Unicode);
    for message in messages {
        eprintln!("{}", renderer.render(std::slice::from_ref(message)));
    }
}

#[allow(clippy::type_complexity)]
fn index_mod<'vfs>(
    vfs: &'vfs Vfs<'vfs>,
    handle: OpenModHandle,
    name: String,
) -> Result<(Box<dyn LuaFS + 'vfs>, Vec<(String, VirtualFile<'vfs>)>)> {
    let mut files = Vec::new();

    let lua_fs: Box<dyn LuaFS + 'vfs> = match handle {
        OpenModHandle::Directory { path } => {
            for result in WalkDir::new(&path).into_iter() {
                let entry = result?;

                if entry.file_type().is_file() {
                    let inner_path = entry
                        .path()
                        .strip_prefix(&path)
                        .unwrap()
                        .to_str()
                        .context("Directory mod interior file path is not valid UTF-8")?;
                    let vf = VirtualFile::from_path(entry.path());
                    files.push((inner_path.into(), vf));
                }
            }

            Box::new(LuaDirectoryFS::new(path).context("Failed to canonicalize directory mod path")?)
        }
        OpenModHandle::Zip { archive } => {
            let mut tree = VfsTree::empty();
            let archive = VfsZipArchive::adopt(vfs, archive, name);

            for result in archive.files() {
                let (entry, vf) = result.context("Failed to list zip file contents")?;

                let name = entry.name().context("Zip file member has invalid name")?;
                if name.ends_with(['/', '\\']) {
                    continue;
                }

                let enclosed_name = entry.enclosed_name().unwrap().into_string().unwrap();
                // Yes, we use name for the virtual tree but enclosed_name for the file list.
                // This is how ftlman has historically done it so let's keep that behavior.
                tree.write(&name, vf.clone(), true, false)
                    .context("Failed to write directory mod file into VFS")?;
                files.push((enclosed_name, vf))
            }

            Box::new(LuaVfsFS::new(tree, false))
        }
    };

    Ok((lua_fs, files))
}

struct OutputTree<'vfs> {
    map: HashMap<Arc<str>, VirtualFile<'vfs>>,
    // not very good but good enough?
    lower_map: HashMap<Box<str>, (Arc<str>, VirtualFile<'vfs>)>,
}

impl<'vfs> OutputTree<'vfs> {
    fn new(pkg: VfsPkgArchive<'vfs>) -> Self {
        let files_it = pkg.files();
        let mut map = HashMap::with_capacity(files_it.len());
        let mut lower_map = HashMap::with_capacity(files_it.len());
        for (entry, vf) in pkg.files() {
            let arc_name = Arc::<str>::from(entry.name());
            map.insert(arc_name.clone(), vf.clone());
            lower_map.insert(entry.name().to_lowercase().into_boxed_str(), (arc_name.clone(), vf));
        }

        Self { map, lower_map }
    }

    fn get<'a>(&'a self, path: &'a str) -> Option<&'a VirtualFile<'vfs>> {
        self.map.get(path)
    }

    fn get_case_insensitive<'a>(&'a self, path: &'a str) -> Option<(&'a Arc<str>, &'a VirtualFile<'vfs>)> {
        if let Some((path, file)) = self.map.get_key_value(path) {
            return Some((path, file));
        }

        let lower = path.to_lowercase();
        if let Some((corrected, file)) = self.lower_map.get(&*lower) {
            warn!("Path {path} wasn't found in the archive, using case-insensitive match {corrected} instead");
            Some((corrected, file))
        } else {
            None
        }
    }

    fn update(&mut self, path: Arc<str>, file: VirtualFile<'vfs>) {
        self.map.insert(path.clone(), file.clone());
        let lower = path.to_lowercase();
        self.lower_map.insert(lower.into(), (path, file));
    }
}

struct LuaOutputFS<'a, 'vfs> {
    tree: &'a mut OutputTree<'vfs>,
    // TODO: Don't do this ¯\_(ツ)_/¯
    vtreefs: LuaVfsFS<'vfs>,
}

impl<'a, 'vfs> LuaOutputFS<'a, 'vfs> {
    fn new(tree: &'a mut OutputTree<'vfs>) -> Result<Self> {
        let mut vtree = VfsTree::empty();

        for (name, vf) in tree.map.iter() {
            vtree
                .write(name, vf.clone(), true, false)
                .with_context(|| format!("Failed to write {name} into temporary VFS tree"))?;
        }

        Ok(Self {
            tree,
            vtreefs: LuaVfsFS::new(vtree, true),
        })
    }
}

impl<'a, 'vfs> LuaFS for LuaOutputFS<'a, 'vfs> {
    fn stat(&mut self, path: &str) -> std::io::Result<Option<crate::lua::io::LuaFileStats>> {
        self.vtreefs.stat(path)
    }

    fn ls(&mut self, path: &str) -> std::io::Result<Vec<crate::lua::io::LuaDirEnt>> {
        self.vtreefs.ls(path)
    }

    fn read_whole(&mut self, path: &str) -> std::io::Result<Arc<Vec<u8>>> {
        self.vtreefs.read_whole(path)
    }

    fn write_whole(&mut self, path: &str, data: &[u8]) -> std::io::Result<()> {
        let file = VirtualFile::from_vec(data.to_vec());

        self.vtreefs.write_whole_file(path, file.clone())?;
        let normalized_path = path_tree::parse_path(path).unwrap().join("/");
        self.tree.update(normalized_path.into(), file);

        Ok(())
    }
}

fn apply_mods<'vfs>(
    vfs: &'vfs Vfs<'vfs>,
    mods: Vec<Mod>,
    pkg: VfsPkgArchive<'vfs>,
    on_progress: &mut dyn FnMut(ApplyStage),
    mut diagnostics: Option<&mut Diagnostics<'_>>,
    print_diagnostics: bool,
) -> Result<OutputTree<'vfs>> {
    let lua = ModLuaRuntime::new().context("Failed to initiailize Lua runtime")?;
    let mut current = OutputTree::new(pkg);

    for m in mods.into_iter().filter(|x| x.enabled) {
        let mod_name = m.title_or_filename();
        info!("Applying mod {mod_name}");

        let handle = m
            .source
            .open()
            .with_context(|| format!("Failed to open mod {}", m.filename()))?;
        let (mut mod_lua_fs, mod_paths) = index_mod(vfs, handle, format!("mods/{}", m.filename()))
            .with_context(|| format!("Failed to index mod {}", m.filename()))?;
        let mut skipped_top_level_dirs = HashSet::new();
        let path_count = mod_paths.len();

        for (j, (mut name, mod_file)) in mod_paths.into_iter().enumerate() {
            // FIXME: handle this somewhere else... not here
            let fixed_name = name.replace('\\', "/");
            let archive_name = std::mem::replace(&mut name, fixed_name);

            if name.starts_with("mod-appendix/") || 
                // example_layout_syntax.xml is used by Hyperspace to detect when
                // Hyperspace.ftl has been accidentally patched alongside Multiverse
                (m.is_hyperspace_ftl && name == "example_layout_syntax.xml")
            {
                trace!("Skipping {name}");
                continue;
            }

            if !KNOWN_TOP_LEVEL_DIRS.is_match(&name) {
                // Slipstream doesn't allow unknown top-level directories,
                // but it does allow unknown top-level files.
                if let Some(dirsep) = name.find('/') {
                    let mut dir = name;
                    dir.truncate(dirsep);
                    // POV: HashSet::get_or_insert is unstable
                    if !skipped_top_level_dirs.contains(&dir) {
                        warn!("Skipping unrecognized top-level directory {dir}");
                        skipped_top_level_dirs.insert(dir);
                    }
                    continue;
                }
            }

            on_progress(ApplyStage::Mod {
                mod_name: mod_name.to_owned(),
                file_idx: j,
                files_total: path_count,
            });

            let read_mod_file_as_text = || {
                mod_file
                    .with_read(|x| read_encoded_text(x))
                    .with_context(|| format!("Could not read {archive_name} from {}", m.filename()))
            };

            if let Some((real_stem, operation)) = AppendType::from_filename(&name) {
                let target_name = format!("{real_stem}.xml");

                let Some((real_target_name, input_file)) = current.get_case_insensitive(&target_name) else {
                    warn!("Ignoring {name} with non-existent base file");
                    continue;
                };
                let real_target_name = real_target_name.clone();

                let original_bytes = input_file
                    .read()
                    .with_context(|| format!("Failed to read base file {real_target_name}"))?;
                let original_text = std::str::from_utf8(&original_bytes)
                    .with_context(|| format!("Failed to decode base file {real_target_name}"))?;

                trace!("Patching {real_target_name} according to {name}");

                let append_text = read_mod_file_as_text()?;

                let new_text = match operation {
                    AppendType::Xml(xml_append_type) => apply_one_xml(
                        original_text,
                        &append_text,
                        xml_append_type,
                        diagnostics
                            .as_deref_mut()
                            .map(|diagnostics| (diagnostics, Some(concat_into_box(&[m.filename(), "/", &name])))),
                    ),
                    AppendType::LuaAppend => {
                        let mut output_fs = LuaOutputFS::new(&mut current)
                            .context("Failed to set up Lua filesystem for current file state")?;
                        match lua.with_filesystems(
                            [
                                ("pkg", &mut output_fs as &mut dyn LuaFS),
                                ("mod", &mut *mod_lua_fs as &mut dyn LuaFS),
                            ],
                            || {
                                Ok(apply_one_lua(
                                    original_text,
                                    &append_text,
                                    &format!("@{name}"),
                                    Some(&format!("/{name}")),
                                    &lua,
                                ))
                            },
                        ) {
                            Ok(Ok(text)) => Ok(text),
                            Ok(Err(other_error)) => Err(other_error),
                            Err(lua_error) => Err(lua_error.into()),
                        }
                    }
                }
                .with_context(|| format!("Could not patch XML file {real_target_name} according to {name}"))?;

                if print_diagnostics && let Some(diag) = diagnostics.as_deref_mut() {
                    log_diagnostic_messages(&diag.take_messages());
                }

                current.update(real_target_name, VirtualFile::from_vec(new_text.into_bytes()));
            } else if name.ends_with(".xml.rawclobber") || name.ends_with(".rawclobber.xml") {
                let target_name = name.strip_suffix(".rawclobber.xml").map_or_else(
                    || name.strip_suffix(".rawclobber").unwrap().to_owned(),
                    |n| format!("{n}.xml"),
                );

                let text = read_mod_file_as_text()?;

                if current.get(&target_name).is_some() {
                    trace!("Overwriting {target_name}");
                } else {
                    trace!("Inserting {target_name}")
                }

                current.update(target_name.into(), VirtualFile::from_vec(text.into_bytes()));
            } else {
                if current.get(&name).is_some() {
                    trace!("Overwriting {name}");
                } else {
                    trace!("Inserting {name}");
                }

                if name.ends_with(".xml") {
                    let original_text = read_mod_file_as_text()?;

                    let mut reader = speedy_xml::Reader::with_options(
                        &original_text,
                        speedy_xml::reader::Options::default()
                            .allow_top_level_text(true)
                            .allow_unclosed_tags(true),
                    );
                    let mut writer = speedy_xml::Writer::new(std::io::Cursor::new(vec![]));
                    let mut element_stack = vec![];

                    while let Some(event) = reader
                        .next()
                        .transpose()
                        .with_context(|| format!("XML parse error encountered while processing xml file {name}"))?
                    {
                        match event {
                            speedy_xml::reader::Event::Start(start) => {
                                if start
                                    .prefix()
                                    .is_some_and(|x| ["mod", "mod-append", "mod-overwrite"].contains(&x))
                                {
                                    warn!("Useless mod namespaced tag present in non-append xml file {name}");
                                }
                                element_stack.push((start.prefix(), start.name()));
                                writer.write_event(&event)?;
                            }
                            speedy_xml::reader::Event::End(_) => {
                                if let Some((prefix, name)) = element_stack.pop() {
                                    writer.write_end(prefix, name)?;
                                }
                            }
                            event => writer.write_event(&event)?,
                        }
                    }

                    for (prefix, name) in element_stack.into_iter().rev() {
                        writer.write_end(prefix, name)?;
                    }

                    current.update(name.into(), VirtualFile::from_vec(writer.finish()?.into_inner()));
                } else if !IGNORED_FILES_REGEX.is_match(&name) {
                    let new_file = if name.ends_with(".txt") {
                        let decoded_text = read_mod_file_as_text()?;
                        let converted_text = match convert_lf_to_crlf(&decoded_text) {
                            Cow::Borrowed(_) => decoded_text,
                            Cow::Owned(converted) => converted,
                        };
                        VirtualFile::from_vec(converted_text.into_bytes())
                    } else {
                        mod_file
                    };

                    current.update(name.into(), new_file);
                }
            }
        }
        trace!("Applied {}", m.filename());
    }

    Ok(current)
}

pub fn apply_ftl(
    ftl_path: &Path,
    mods: Vec<Mod>,
    on_progress: &mut dyn FnMut(ApplyStage),
    diagnostics: Option<&mut Diagnostics<'_>>,
    print_diagnostics: bool,
) -> Result<()> {
    on_progress(ApplyStage::Preparing);

    let (vanilla_file, target_file) = {
        let vanilla_path = ftl_path.join("ftl.dat.vanilla");
        let target_path = ftl_path.join("ftl.dat");

        if !vanilla_path
            .try_exists()
            .context("Failed to check dat backup existence")?
        {
            std::fs::copy(&target_path, &vanilla_path).context("Failed to backup ftl.dat")?;
        }

        (
            std::fs::OpenOptions::new()
                .read(true)
                .open(vanilla_path)
                .context("Failed to open ftl.dat.vanilla")?,
            std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(target_path)
                .context("Failed to open ftl.dat")?,
        )
    };

    let vanilla_pkg = silpkg::sync::Pkg::parse(vanilla_file).context("Failed to parse ftl.dat.vanilla")?;
    let mut target_pkg = silpkg::sync::Pkg::create(target_file).context("Failed to write ftl.dat header")?;

    Vfs::with_new(|vfs| -> Result<()> {
        let output = apply_mods(
            vfs,
            mods,
            VfsPkgArchive::adopt(vfs, vanilla_pkg, "ftl.dat".to_owned()),
            on_progress,
            diagnostics,
            print_diagnostics,
        )?;

        const INSERT_FLAGS: silpkg::Flags = silpkg::Flags {
            compression: silpkg::EntryCompression::None,
        };

        let files_total = output.map.len();
        for (i, (name, vf)) in output.map.into_iter().enumerate() {
            trace!("Inserting {vf:?} into ftl.dat as {name}");

            on_progress(ApplyStage::Packing {
                file_idx: i,
                files_total,
            });

            target_pkg
                .insert((&*name).into(), INSERT_FLAGS)
                .map_err(anyhow::Error::from)
                .and_then(|mut writer| {
                    vf.with_read(|reader| std::io::copy(reader, &mut writer).map(|_| ()))
                        .map_err(anyhow::Error::from)
                })
                .with_context(|| format!("Failed to insert {name} into ftl.dat"))?
        }

        target_pkg.flush()?;

        Ok(())
    })
}

#[derive(Debug)]
pub enum HyperspaceProgress {
    DownloadStarted { is_patch: bool, version: Box<str> },
    ProgressMade { current: u64, max: u64 },
    Installing,
}

pub fn apply_hyperspace(
    ftl_path: &Path,
    installer: hyperspace::Installer,
    release: hyperspace::HyperspaceRelease,
    mut on_progress: impl FnMut(HyperspaceProgress),
) -> Result<Vec<u8>> {
    let asset = release.find_asset_for(installer.platform())?;
    let zip_data = CACHE.read_or_create_key("hyperspace", asset.cache_key(), || {
        on_progress(HyperspaceProgress::DownloadStarted {
            is_patch: false,
            version: release.name().into(),
        });

        asset.fetch(|current, max| on_progress(HyperspaceProgress::ProgressMade { current, max }))
    })?;
    let mut zip = ZipArchive::new(Cursor::new(zip_data))?;

    let patch_data = if let Some(patch) = installer
        .find_patch(release.version().context("Hyperspace has no version")?)
        .context("Failed to find appropriate patch")?
    {
        if patch.is_remote() {
            on_progress(HyperspaceProgress::DownloadStarted {
                is_patch: true,
                version: installer.ftl_version().name().into(),
            })
        }

        Some(
            patch
                .fetch_or_load_cached(&mut zip, |current, max| {
                    on_progress(HyperspaceProgress::ProgressMade { current, max })
                })
                .context("Failed to download patch")?,
        )
    } else {
        None
    };

    on_progress(HyperspaceProgress::Installing);
    installer.install(ftl_path, &mut zip, patch_data.as_deref())?;
    release.extract_hyperspace_ftl(&mut zip)
}

pub fn apply(
    ftl_path: PathBuf,
    state: Arc<Mutex<SharedState>>,
    hs: Option<hyperspace::Installer>,
    diagnostics: Option<&mut Diagnostics<'_>>,
) -> Result<()> {
    let mut lock = state.lock();

    if lock.locked {
        bail!("Apply process already running");
    }
    lock.locked = true;
    let mut mods = lock.mods.clone();

    let apply_start = Instant::now();

    if let Some(installer) = hs {
        if let Some(HyperspaceState { release }) = lock.hyperspace.clone() {
            drop(lock);

            let hyperspace_ftl = apply_hyperspace(&ftl_path, installer, release, |message| {
                let mut lock = state.lock();

                match message {
                    HyperspaceProgress::DownloadStarted { is_patch, version } => {
                        lock.apply_stage = Some(ApplyStage::Downloading {
                            is_patch,
                            version: Some(version.into()),
                            progress: None,
                        })
                    }
                    HyperspaceProgress::ProgressMade { current, max } => {
                        let Some(ApplyStage::Downloading { ref mut progress, .. }) = lock.apply_stage else {
                            unreachable!();
                        };

                        *progress = Some((current, max));
                    }
                    HyperspaceProgress::Installing => lock.apply_stage = Some(ApplyStage::InstallingHyperspace),
                }

                lock.ctx.request_repaint();
            })
            .context("Failed to install Hyperspace")?;

            mods.insert(
                0,
                Mod {
                    is_hyperspace_ftl: true,
                    ..Mod::new_with_enabled(
                        ModSource::InMemoryZip {
                            filename: "hyperspace.ftl".to_string(),
                            data: Arc::new(hyperspace_ftl),
                        },
                        true,
                    )
                },
            );
        } else {
            drop(lock);

            installer.disable(&ftl_path)?;
        };
    } else {
        drop(lock);
    };

    apply_ftl(
        &ftl_path,
        mods,
        &mut |stage| {
            let mut lock = state.lock();
            lock.apply_stage = Some(stage);
            lock.ctx.request_repaint();
        },
        diagnostics,
        true,
    )?;

    hyperspace::sign_if_macos_app(&ftl_path)?;

    let apply_duration = Instant::now() - apply_start;

    let ts = jiff::Zoned::now();
    info!(
        "Apply succeeded in {:.2}s at {:>02}:{:>02}:{:>02}",
        apply_duration.as_secs_f32(),
        ts.hour(),
        ts.minute(),
        ts.second()
    );

    let mut lock = state.lock();
    lock.apply_stage = None;
    lock.locked = false;
    lock.ctx.request_repaint();

    Ok(())
}

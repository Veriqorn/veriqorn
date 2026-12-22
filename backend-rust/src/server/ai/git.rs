//! Reads the files of one commit from a Git server over HTTPS.
//!
//! The server image has no `git`, and a `git` process would not keep to the
//! outbound policy. So this is the part of the smart HTTP protocol that a
//! shallow clone needs: the references, one pack with one commit, and the
//! objects in that pack. Everything stays in memory; nothing is written to disk.

use super::repositories::{Filter, Selection};
use crate::server::{
    outbound::{OutboundRequest, OutboundResponse},
    state::ServerState,
};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use flate2::{Decompress, FlushDecompress, Status};
use ring::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY};
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
    time::Duration,
};
use url::Url;

const REFERENCES_LIMIT: usize = 32 * 1024 * 1024;
const PACK_LIMIT: usize = 128 * 1024 * 1024;
/// The size of all objects of a pack together.
const OBJECTS_LIMIT: usize = 256 * 1024 * 1024;
/// Directories may repeat, so a small pack can describe an endless tree.
const ENTRIES_LIMIT: usize = 500_000;
/// The longest path, as in Linux.
const PATH_LIMIT: usize = 4096;
/// The size of all paths together. A small directory with a long path makes many
/// of them.
const PATHS_LIMIT: usize = 64 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// The server packs the commit before it answers.
const PACK_TIMEOUT: Duration = Duration::from_secs(120);

pub struct Remote {
    pub url: Url,
    /// A branch or a tag. The default branch otherwise.
    pub branch: Option<String>,
    pub authorization: Option<HeaderValue>,
}

/// A commit that the server offers.
#[derive(Debug)]
pub struct Head {
    pub commit: String,
    /// The address that answered.
    url: Url,
    capabilities: Vec<String>,
}

type Id = [u8; 20];

fn broken(what: &str) -> String {
    format!("the Git server sent {what}")
}

impl Remote {
    /// Asks for the commit of the branch.
    pub async fn head(&self, state: &ServerState) -> Result<Head, String> {
        let mut last = StatusCode::NOT_FOUND;
        for url in self.addresses() {
            let mut target = service(&url, &["info", "refs"])?;
            target.set_query(Some("service=git-upload-pack"));
            let response = self
                .send(state, Method::GET, &target, Vec::new(), CONNECT_TIMEOUT)
                .await?;
            last = response.status;
            if last.is_success() {
                let body = response
                    .bytes(REFERENCES_LIMIT, PACK_TIMEOUT)
                    .await
                    .map_err(|error| error.message.into_owned())?;
                let (commit, capabilities) = head(&body, self.branch.as_deref())?;
                return Ok(Head {
                    commit,
                    url,
                    capabilities,
                });
            }
        }
        Err(format!("the Git server answered HTTP {}", last.as_u16()))
    }

    /// Some servers know a repository only with `.git`, others only without.
    fn addresses(&self) -> Vec<Url> {
        let path = self.url.path().trim_end_matches('/');
        let mut addresses = vec![self.url.clone()];
        if !path.ends_with(".git") {
            let mut other = self.url.clone();
            other.set_path(&format!("{path}.git"));
            addresses.push(other);
        }
        addresses
    }

    /// Downloads the commit and returns its files that pass the filter.
    pub async fn files(
        &self,
        state: &ServerState,
        head: &Head,
        filter: Filter,
    ) -> Result<Vec<(String, String)>, String> {
        let request = pack_request(head)?;
        let target = service(&head.url, &["git-upload-pack"])?;
        let response = self
            .send(state, Method::POST, &target, request, PACK_TIMEOUT)
            .await?;
        if !response.status.is_success() {
            let status = response.status.as_u16();
            return Err(format!("the Git server answered HTTP {status}"));
        }
        let body = response
            .bytes(PACK_LIMIT, PACK_TIMEOUT)
            .await
            .map_err(|error| error.message.into_owned())?;
        let commit = head.commit.clone();
        tokio::task::spawn_blocking(move || {
            let pack = unwrap_pack(&body)?;
            drop(body);
            Pack::read(&pack)?.files(&commit, &filter)
        })
        .await
        .map_err(|_| "the pack could not be read".to_owned())?
    }

    async fn send(
        &self,
        state: &ServerState,
        method: Method,
        url: &Url,
        body: Vec<u8>,
        timeout: Duration,
    ) -> Result<OutboundResponse, String> {
        let mut headers: Vec<(HeaderName, HeaderValue)> =
            vec![(header::USER_AGENT, HeaderValue::from_static("git/veriqorn"))];
        if method == Method::POST {
            headers.push((
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/x-git-upload-pack-request"),
            ));
        }
        if let Some(value) = &self.authorization {
            headers.push((header::AUTHORIZATION, value.clone()));
        }
        let request = OutboundRequest {
            method,
            headers,
            body: body.into(),
            timeout,
        };
        let config = &state.config;
        config
            .outbound
            .request(url.as_str(), request, &config.trust)
            .await
            .map_err(|error| error.message.into_owned())
    }
}

fn service(url: &Url, path: &[&str]) -> Result<Url, String> {
    let mut url = url.clone();
    url.path_segments_mut()
        .map_err(|()| "the repository URL has no path".to_owned())?
        .pop_if_empty()
        .extend(path);
    Ok(url)
}

/// Takes one packet line. `None` is a separator between two sections.
fn packet<'a>(input: &mut &'a [u8]) -> Result<Option<&'a [u8]>, String> {
    let invalid = || broken("an answer that is not Git");
    let (length, rest) = input.split_at_checked(4).ok_or_else(invalid)?;
    let length = std::str::from_utf8(length)
        .ok()
        .and_then(|length| usize::from_str_radix(length, 16).ok())
        .ok_or_else(invalid)?;
    if length < 4 {
        *input = rest;
        return Ok(None);
    }
    let (data, rest) = rest.split_at_checked(length - 4).ok_or_else(invalid)?;
    *input = rest;
    Ok(Some(data))
}

/// Finds the commit in the list of references.
fn head(mut body: &[u8], branch: Option<&str>) -> Result<(String, Vec<String>), String> {
    let first = packet(&mut body)?.unwrap_or_default();
    if !first.starts_with(b"# service=git-upload-pack") || packet(&mut body)?.is_some() {
        return Err(broken("an answer that is not Git"));
    }
    let mut capabilities = Vec::new();
    let mut references = HashMap::new();
    while !body.is_empty() {
        let Some(line) = packet(&mut body)? else {
            break;
        };
        let line = String::from_utf8_lossy(line);
        let (line, extra) = line.split_once('\0').unwrap_or((&line, ""));
        if let Some(message) = line.strip_prefix("ERR ") {
            let message = super::prefix(message.trim(), 200);
            return Err(format!("the Git server refused: {message}"));
        }
        capabilities.extend(extra.split_whitespace().map(str::to_owned));
        if let Some((id, name)) = line.trim_end().split_once(' ') {
            references.insert(name.to_owned(), id.to_owned());
        }
    }
    let names = match branch {
        None => vec!["HEAD".to_owned()],
        Some(name) => vec![
            format!("refs/heads/{name}"),
            // The commit of an annotated tag.
            format!("refs/tags/{name}^{{}}"),
            format!("refs/tags/{name}"),
        ],
    };
    let commit = names
        .iter()
        .find_map(|name| references.get(name))
        .ok_or_else(|| match branch {
            None => "the repository has no commits".to_owned(),
            Some(name) => format!("the repository has no branch {name}"),
        })?;
    if parse_id(commit).is_none() {
        return Err("only repositories with SHA-1 ids are supported".into());
    }
    Ok((commit.clone(), capabilities))
}

fn parse_id(text: &str) -> Option<Id> {
    if text.len() != 40 || !text.is_ascii() {
        return None;
    }
    let mut id = [0; 20];
    for (index, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(id)
}

/// Asks for one commit without its history.
fn pack_request(head: &Head) -> Result<Vec<u8>, String> {
    let offers = |name: &str| head.capabilities.iter().any(|offer| offer == name);
    if !offers("side-band-64k") || !offers("shallow") {
        return Err("the Git server has no shallow clones".into());
    }
    let mut request = Vec::new();
    let mut line = |text: String| {
        request.extend(format!("{:04x}{text}\n", text.len() + 5).into_bytes());
    };
    let wanted: Vec<_> = ["ofs-delta", "no-progress", "filter"]
        .into_iter()
        .filter(|name| offers(name))
        .collect();
    line(format!(
        "want {} side-band-64k shallow {} agent=git/veriqorn",
        head.commit,
        wanted.join(" ")
    ));
    line("deepen 1".into());
    if offers("filter") {
        // Larger files are not indexed.
        line(format!("filter blob:limit={}", Filter::MAX_FILE_BYTES));
    }
    request.extend(b"00000009done\n");
    Ok(request)
}

/// The pack inside the packets of the answer.
fn unwrap_pack(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let mut pack = Vec::with_capacity(body.len());
    while !body.is_empty() {
        let Some(data) = packet(&mut body)? else {
            continue;
        };
        match data {
            [1, data @ ..] => pack.extend_from_slice(data),
            [3, message @ ..] | [b'E', b'R', b'R', b' ', message @ ..] => {
                let message = String::from_utf8_lossy(message);
                let message = super::prefix(message.trim(), 200);
                return Err(format!("the Git server refused: {message}"));
            }
            // Progress, the shallow commit and NAK.
            _ => {}
        }
    }
    Ok(pack)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Commit,
    Tree,
    Blob,
    Tag,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Tree => "tree",
            Self::Blob => "blob",
            Self::Tag => "tag",
        }
    }
}

type Object = (Kind, Rc<[u8]>);

/// The objects of a pack.
struct Pack(HashMap<Id, Object>);

struct Reader<'a> {
    data: &'a [u8],
    position: usize,
}

impl Reader<'_> {
    fn byte(&mut self) -> Result<u8, String> {
        let byte = self.data.get(self.position).copied();
        self.position += 1;
        byte.ok_or_else(|| broken("an incomplete pack"))
    }

    /// The type and the size of an object.
    fn object_header(&mut self) -> Result<(u8, usize), String> {
        let mut byte = self.byte()?;
        let kind = byte >> 4 & 7;
        let mut size = u64::from(byte & 15);
        let mut shift = 4;
        while byte & 128 != 0 {
            byte = self.byte()?;
            if shift > 40 {
                return Err(broken("an object that is too large"));
            }
            size |= u64::from(byte & 127) << shift;
            shift += 7;
        }
        let size = usize::try_from(size).map_err(|_| broken("an object that is too large"))?;
        Ok((kind, size))
    }

    /// How far back the base of a delta is.
    fn base_offset(&mut self) -> Result<usize, String> {
        let mut byte = self.byte()?;
        let mut offset = usize::from(byte & 127);
        while byte & 128 != 0 {
            byte = self.byte()?;
            offset = offset
                .checked_add(1)
                .and_then(|offset| offset.checked_mul(128))
                .ok_or_else(|| broken("a delta without a base"))?
                | usize::from(byte & 127);
        }
        Ok(offset)
    }

    fn inflate(&mut self, size: usize) -> Result<Vec<u8>, String> {
        let invalid = || broken("a damaged pack");
        let mut inflater = Decompress::new(true);
        // Room for one byte more, to notice an object that is longer.
        let mut output = Vec::with_capacity(size + 1);
        loop {
            let read = usize::try_from(inflater.total_in()).map_err(|_| invalid())?;
            let input = self.data.get(self.position + read..).ok_or_else(invalid)?;
            let before = (inflater.total_in(), output.len());
            let status = inflater
                .decompress_vec(input, &mut output, FlushDecompress::Finish)
                .map_err(|_| invalid())?;
            if status == Status::StreamEnd {
                break;
            }
            if before == (inflater.total_in(), output.len()) {
                return Err(invalid());
            }
        }
        if output.len() != size {
            return Err(invalid());
        }
        self.position += usize::try_from(inflater.total_in()).map_err(|_| invalid())?;
        Ok(output)
    }
}

impl Pack {
    fn read(data: &[u8]) -> Result<Self, String> {
        let invalid = || broken("a damaged pack");
        let end = data.len().checked_sub(20).ok_or_else(invalid)?;
        let (data, checksum) = data.split_at(end);
        if sha1(&[data]) != checksum || !data.starts_with(b"PACK\0\0\0\x02") || data.len() < 12 {
            return Err(invalid());
        }
        let count = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);
        if usize::try_from(count).map_or(true, |count| count > ENTRIES_LIMIT) {
            return Err("the repository has too many files".into());
        }
        let mut reader = Reader { data, position: 12 };
        let mut objects: HashMap<Id, Object> = HashMap::new();
        let mut by_offset: HashMap<usize, Object> = HashMap::new();
        // Deltas by the id of their base, which may come later in the pack.
        let mut waiting: HashMap<Id, Vec<Vec<u8>>> = HashMap::new();
        let mut total = 0;
        let mut account = |size: usize| {
            total += size;
            if total > OBJECTS_LIMIT {
                Err("the repository is too large".to_owned())
            } else {
                Ok(())
            }
        };
        for _ in 0..count {
            let offset = reader.position;
            let (kind, size) = reader.object_header()?;
            account(size)?;
            let object = match kind {
                1..=4 => {
                    let kind =
                        [Kind::Commit, Kind::Tree, Kind::Blob, Kind::Tag][usize::from(kind) - 1];
                    (kind, reader.inflate(size)?.into())
                }
                6 => {
                    let back = reader.base_offset()?;
                    let base = offset
                        .checked_sub(back)
                        .and_then(|base| by_offset.get(&base))
                        .cloned()
                        .ok_or_else(|| broken("a delta without a base"))?;
                    let delta = reader.inflate(size)?;
                    account(delta_size(&delta)?)?;
                    (base.0, apply(&base.1, &delta)?.into())
                }
                7 => {
                    let end = reader.position + 20;
                    let id = data.get(reader.position..end).ok_or_else(invalid)?;
                    let id: Id = id.try_into().map_err(|_| invalid())?;
                    reader.position = end;
                    let delta = reader.inflate(size)?;
                    account(delta_size(&delta)?)?;
                    waiting.entry(id).or_default().push(delta);
                    continue;
                }
                _ => return Err(invalid()),
            };
            by_offset.insert(offset, object.clone());
            objects.insert(object_id(&object), object);
        }
        // An object can be the base of others in turn. Each is visited once, so
        // the order in the pack does not matter.
        let mut bases: Vec<Id> = objects.keys().copied().collect();
        while let Some(id) = bases.pop() {
            let Some(deltas) = waiting.remove(&id) else {
                continue;
            };
            let (kind, base) = objects[&id].clone();
            for delta in deltas {
                let object: Object = (kind, apply(&base, &delta)?.into());
                let id = object_id(&object);
                objects.insert(id, object);
                bases.push(id);
            }
        }
        if !waiting.is_empty() {
            return Err(broken("a delta without a base"));
        }
        Ok(Self(objects))
    }

    fn object(&self, id: &Id, kind: Kind) -> Result<&[u8], String> {
        match self.0.get(id) {
            Some((found, data)) if *found == kind => Ok(data),
            _ => Err(broken("an incomplete pack")),
        }
    }

    /// The text files of a commit that pass the filter, sorted by path.
    fn files(&self, commit: &str, filter: &Filter) -> Result<Vec<(String, String)>, String> {
        let invalid = || broken("a damaged object");
        let id = parse_id(commit).ok_or_else(invalid)?;
        let commit = self.object(&id, Kind::Commit)?;
        let tree = commit
            .strip_prefix(b"tree ")
            .and_then(|rest| std::str::from_utf8(rest.get(..40)?).ok())
            .and_then(parse_id)
            .ok_or_else(invalid)?;
        let mut files = Vec::new();
        let mut selection = Selection::default();
        let (mut entries, mut paths) = (0, 0);
        let mut directories = vec![(String::new(), tree)];
        // Files without text. Many names can share one, which is read once.
        let mut skipped = HashSet::new();
        while let Some((prefix, id)) = directories.pop() {
            let mut tree = self.object(&id, Kind::Tree)?;
            while !tree.is_empty() {
                entries += 1;
                if entries > ENTRIES_LIMIT {
                    return Err("the repository has too many files".into());
                }
                // A mode has up to six digits.
                let space = tree.iter().take(7).position(|byte| *byte == b' ');
                let (mode, rest) = tree.split_at(space.ok_or_else(invalid)?);
                let end = rest.iter().position(|byte| *byte == 0);
                let (name, rest) = rest.split_at(end.ok_or_else(invalid)?);
                let id = rest.get(1..21).ok_or_else(invalid)?;
                let id: Id = id.try_into().map_err(|_| invalid())?;
                tree = &rest[21..];
                if prefix.len() + name.len() - 1 > PATH_LIMIT {
                    return Err("the repository has a path that is too long".into());
                }
                let name = String::from_utf8_lossy(&name[1..]);
                let mut keep = |end| {
                    let path = format!("{prefix}{name}{end}");
                    paths += path.len();
                    let fits = paths <= PATHS_LIMIT;
                    fits.then_some(path)
                        .ok_or("the paths of the repository are too long together")
                };
                match mode {
                    b"40000" if filter.enters(&name) => directories.push((keep("/")?, id)),
                    // Links and submodules have other modes. A file that the
                    // server left out is too large.
                    b"100644" | b"100755" | b"100664"
                        if filter.takes(&prefix, &name) && !skipped.contains(&id) =>
                    {
                        if let Ok(data) = self.object(&id, Kind::Blob) {
                            match selection.add(data)? {
                                Some(text) => files.push((keep("")?, text)),
                                None => {
                                    skipped.insert(id);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(files)
    }
}

fn sha1(parts: &[&[u8]]) -> Id {
    let mut context = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
    parts.iter().for_each(|part| context.update(part));
    let mut id = [0; 20];
    id.copy_from_slice(context.finish().as_ref());
    id
}

fn object_id((kind, data): &Object) -> Id {
    let header = format!("{} {}\0", kind.name(), data.len());
    sha1(&[header.as_bytes(), data])
}

/// Reads a size in front of the instructions of a delta.
fn size(delta: &mut &[u8]) -> Result<usize, String> {
    let mut size = 0;
    let mut shift = 0;
    loop {
        let (byte, rest) = delta
            .split_first()
            .ok_or_else(|| broken("a damaged delta"))?;
        *delta = rest;
        if shift > 28 {
            return Err(broken("an object that is too large"));
        }
        size |= usize::from(byte & 127) << shift;
        shift += 7;
        if byte & 128 == 0 {
            return Ok(size);
        }
    }
}

/// The size of the object that a delta makes.
fn delta_size(mut delta: &[u8]) -> Result<usize, String> {
    size(&mut delta)?;
    size(&mut delta)
}

fn apply(base: &[u8], mut delta: &[u8]) -> Result<Vec<u8>, String> {
    let invalid = || broken("a damaged delta");
    if size(&mut delta)? != base.len() {
        return Err(invalid());
    }
    let expected = size(&mut delta)?;
    let mut output = Vec::with_capacity(expected);
    while let Some((instruction, rest)) = delta.split_first() {
        delta = rest;
        if instruction & 128 == 0 {
            let (data, rest) = delta
                .split_at_checked(usize::from(*instruction))
                .filter(|(data, _)| !data.is_empty())
                .ok_or_else(invalid)?;
            output.extend_from_slice(data);
            delta = rest;
        } else {
            // Four bytes of the offset and three of the length, each optional.
            let mut fields = [0_usize; 7];
            for (bit, field) in fields.iter_mut().enumerate() {
                if instruction & 1 << bit != 0 {
                    let (byte, rest) = delta.split_first().ok_or_else(invalid)?;
                    *field = usize::from(*byte);
                    delta = rest;
                }
            }
            let start = fields[0] | fields[1] << 8 | fields[2] << 16 | fields[3] << 24;
            let length = match fields[4] | fields[5] << 8 | fields[6] << 16 {
                0 => 0x10000,
                length => length,
            };
            let end = start.checked_add(length).ok_or_else(invalid)?;
            output.extend_from_slice(base.get(start..end).ok_or_else(invalid)?);
        }
        if output.len() > expected {
            return Err(invalid());
        }
    }
    if output.len() == expected {
        Ok(output)
    } else {
        Err(invalid())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::server::ai::testing::{Stub, state};
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    fn line(text: &str) -> String {
        format!("{:04x}{text}", text.len() + 4)
    }

    /// A repository with one commit, as a Git server sends it.
    #[derive(Clone)]
    pub struct Repository {
        pub commit: String,
        pack: Vec<u8>,
    }

    fn entry(kind: u8, size: usize, extra: &[u8], data: &[u8]) -> Vec<u8> {
        let mut entry = Vec::new();
        let mut byte = kind << 4 | (size & 15) as u8;
        let mut rest = size >> 4;
        while rest > 0 {
            entry.push(byte | 128);
            byte = (rest & 127) as u8;
            rest >>= 7;
        }
        entry.push(byte);
        entry.extend_from_slice(extra);
        let mut encoder = ZlibEncoder::new(entry, Compression::fast());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn tree(entries: &[(&str, &str, Id)]) -> Vec<u8> {
        let mut tree = Vec::new();
        for (mode, name, id) in entries {
            tree.extend(format!("{mode} {name}\0").bytes());
            tree.extend(id);
        }
        tree
    }

    fn hex(id: Id) -> String {
        crate::server::hex(&id)
    }

    impl Repository {
        /// `src/a.rs`, a copy of it with one more line as a delta, a file in a
        /// directory that is not indexed, and a link.
        pub fn new(content: &str) -> Self {
            let id = |kind, data: &[u8]| object_id(&(kind, data.into()));
            let blob = content.as_bytes().to_vec();
            let copy = format!("{content}// more\n").into_bytes();
            assert!(blob.len() < 128 && copy.len() < 128);
            let mut delta = vec![blob.len() as u8, copy.len() as u8];
            delta.extend([0b1001_0000, blob.len() as u8, 8]);
            delta.extend(b"// more\n");
            let (blob_id, copy_id) = (id(Kind::Blob, &blob), id(Kind::Blob, &copy));
            let src = tree(&[
                ("100644", "a.rs", blob_id),
                ("100755", "b.rs", copy_id),
                ("120000", "link.rs", blob_id),
                ("100644", "photo.png", blob_id),
            ]);
            let src_id = id(Kind::Tree, &src);
            let root = tree(&[("40000", "node_modules", src_id), ("40000", "src", src_id)]);
            let commit = format!("tree {}\nauthor x\n\nmessage\n", hex(id(Kind::Tree, &root)));
            let mut pack = b"PACK\0\0\0\x02\0\0\0\x05".to_vec();
            // The delta names a base that comes after it.
            pack.extend(entry(7, delta.len(), &blob_id, &delta));
            for (kind, data) in [
                (3, &blob),
                (2, &src),
                (2, &root),
                (1, &commit.clone().into_bytes()),
            ] {
                pack.extend(entry(kind, data.len(), &[], data));
            }
            let checksum = sha1(&[&pack]);
            pack.extend(checksum);
            Self {
                commit: hex(id(Kind::Commit, commit.as_bytes())),
                pack,
            }
        }

        pub fn references(&self) -> Vec<u8> {
            let commit = &self.commit;
            [
                line("# service=git-upload-pack\n"),
                "0000".into(),
                line(&format!(
                    "{commit} HEAD\0ofs-delta side-band-64k shallow filter\n"
                )),
                line(&format!("{commit} refs/heads/main\n")),
                "0000".into(),
            ]
            .concat()
            .into_bytes()
        }

        pub fn answer(&self) -> Vec<u8> {
            let mut answer = line(&format!("shallow {}", self.commit)).into_bytes();
            answer.extend(b"00000008NAK\n");
            for part in self.pack.chunks(100) {
                answer.extend(format!("{:04x}\x01", part.len() + 5).bytes());
                answer.extend(part);
            }
            answer.extend(b"0009\x02done0000");
            answer
        }
    }

    #[test]
    fn a_pack_becomes_the_files_of_its_commit() {
        let repository = Repository::new("fn a() {}\n");
        let pack = unwrap_pack(&repository.answer()).unwrap();
        let files = Pack::read(&pack)
            .unwrap()
            .files(&repository.commit, &Filter::default())
            .unwrap();
        assert_eq!(
            files,
            [
                ("src/a.rs".into(), "fn a() {}\n".into()),
                ("src/b.rs".into(), "fn a() {}\n// more\n".into()),
            ]
        );
        for position in [0, 11, 20, pack.len() / 2, pack.len() - 1] {
            let mut damaged = pack.clone();
            damaged[position] ^= 1;
            assert!(Pack::read(&damaged).is_err());
        }
        assert!(Pack::read(&pack[..pack.len() / 2]).is_err());
    }

    #[test]
    fn a_damaged_object_is_an_error_even_with_a_good_checksum() {
        let pack = unwrap_pack(&Repository::new("fn a() {}\n").answer()).unwrap();
        let body = &pack[..pack.len() - 20];
        for position in 12..body.len() {
            let mut damaged = body.to_vec();
            damaged[position] ^= 0x55;
            let checksum = sha1(&[&damaged]);
            damaged.extend(checksum);
            // Never panics and never loops.
            if let Ok(pack) = Pack::read(&damaged) {
                let _ = pack.files(&"0".repeat(40), &Filter::default());
            }
        }
    }

    fn pack(count: u32, entries: &[Vec<u8>]) -> Vec<u8> {
        let mut pack = b"PACK\0\0\0\x02".to_vec();
        pack.extend(count.to_be_bytes());
        pack.extend(entries.concat());
        let checksum = sha1(&[&pack]);
        pack.extend(checksum);
        pack
    }

    /// Every delta comes before its base, so one pass finds only one of them.
    #[test]
    fn a_long_chain_of_deltas_takes_no_longer_than_its_size() {
        const LENGTH: u32 = 30_000;
        let text = |number: u32| format!("{number:08}").into_bytes();
        let id = |number| object_id(&(Kind::Blob, text(number).into()));
        let mut entries = vec![entry(3, 8, &[], &text(0))];
        for number in 1..LENGTH {
            let delta = [&[8, 8, 8], text(number).as_slice()].concat();
            entries.push(entry(7, delta.len(), &id(number - 1), &delta));
        }
        entries.reverse();
        let data = pack(LENGTH, &entries);
        let started = std::time::Instant::now();
        let objects = Pack::read(&data).unwrap();
        assert_eq!(objects.0.len(), LENGTH as usize);
        assert_eq!(
            objects.object(&id(LENGTH - 1), Kind::Blob).unwrap(),
            text(LENGTH - 1)
        );
        assert!(started.elapsed() < Duration::from_secs(5));

        // Without the first object there is nothing to begin with.
        entries.pop();
        assert!(Pack::read(&pack(LENGTH - 1, &entries)).is_err());
    }

    #[test]
    fn a_pack_has_limits_for_objects_and_paths() {
        let entries = [entry(3, 1, &[], b"a")];
        let error = |count| Pack::read(&pack(count, &entries)).err();
        assert_eq!(error(1), None);
        assert!(error(500_001).unwrap().contains("too many"));

        let files = |name: &str, mode: &str| {
            let blob = (Kind::Blob, b"a".as_slice().into());
            let tree = tree(&[(mode, name, object_id(&blob))]);
            let tree = (Kind::Tree, tree.into());
            let text = format!("tree {}\n", hex(object_id(&tree)));
            let commit = (Kind::Commit, text.as_bytes().into());
            let id = object_id(&commit);
            let objects = [blob, tree, commit].map(|object| (object_id(&object), object));
            Pack(objects.into()).files(&hex(id), &Filter::default())
        };
        assert_eq!(files("a.rs", "100644").unwrap().len(), 1);
        assert_eq!(files(&"a".repeat(4096), "100644").unwrap().len(), 0);
        assert!(files(&"a".repeat(4097), "100644").is_err());
        assert!(files("a.rs", "0000000100644").is_err());
    }

    /// A tree of a few megabytes can repeat a long prefix very often.
    #[test]
    fn all_paths_together_have_a_limit() {
        let files = |mode: &str, count: usize| {
            let target = match mode {
                "40000" => (Kind::Tree, Vec::new().into()),
                _ => (Kind::Blob, b"a".as_slice().into()),
            };
            let names: Vec<String> = (0..count).map(|n| format!("{n:05}.rs")).collect();
            let entries = names.iter().map(|name| (mode, &**name, object_id(&target)));
            let mut tree_of = (Kind::Tree, tree(&entries.collect::<Vec<_>>()).into());
            let mut objects = vec![target.clone()];
            for _ in 0..16 {
                let id = object_id(&tree_of);
                objects.push(tree_of);
                tree_of = (Kind::Tree, tree(&[("40000", &"d".repeat(250), id)]).into());
            }
            let text = format!("tree {}\n", hex(object_id(&tree_of)));
            let commit = (Kind::Commit, text.as_bytes().into());
            let id = object_id(&commit);
            objects.extend([tree_of, commit]);
            let objects = objects
                .into_iter()
                .map(|object| (object_id(&object), object));
            let files = Pack(objects.collect()).files(&hex(id), &Filter::default());
            files.map(|files| files.len())
        };
        for mode in ["100644", "40000"] {
            assert!(files(mode, 10_000).is_ok(), "{mode}");
            let error = files(mode, 20_000).unwrap_err();
            assert!(error.contains("paths"), "{mode} {error}");
        }
    }

    #[test]
    fn the_branch_selects_the_commit() {
        let (one, two, three) = ("1".repeat(40), "2".repeat(40), "3".repeat(40));
        let body = [
            line("# service=git-upload-pack\n"),
            "0000".into(),
            line(&format!("{one} HEAD\0shallow side-band-64k\n")),
            line(&format!("{two} refs/heads/dev\n")),
            line(&format!("{one} refs/tags/v1\n")),
            line(&format!("{three} refs/tags/v1^{{}}\n")),
            "0000".into(),
        ]
        .concat();
        let find = |branch| head(body.as_bytes(), branch).map(|(commit, _)| commit);
        assert_eq!(find(None), Ok(one));
        assert_eq!(find(Some("dev")), Ok(two));
        assert_eq!(find(Some("v1")), Ok(three));
        assert!(find(Some("main")).unwrap_err().contains("no branch main"));
        assert!(head(b"<!DOCTYPE html>", None).is_err());
    }

    #[tokio::test]
    async fn a_commit_is_fetched_from_a_server() {
        let repository = Repository::new("fn a() {}\n");
        let commit = repository.commit.clone();
        let stub = Stub::start(move |request| match request.path.as_str() {
            "/team/app.git/info/refs?service=git-upload-pack" => (200, repository.references()),
            "/team/app.git/git-upload-pack" => (200, repository.answer()),
            _ => (404, Vec::new()),
        })
        .await;
        let remote = |branch: Option<&str>| Remote {
            url: Url::parse(&format!("{}/team/app", stub.origin)).unwrap(),
            branch: branch.map(str::to_owned),
            authorization: Some(HeaderValue::from_static("Basic synthetic")),
        };
        let state = state(&[&stub]);
        let main = remote(Some("main"));
        let head = main.head(&state).await.unwrap();
        assert_eq!(head.commit, commit);
        let files = main.files(&state, &head, Filter::default()).await.unwrap();
        assert_eq!(files.len(), 2);
        let requests = stub.received();
        assert!(
            requests
                .iter()
                .all(|request| request.header("authorization") == "Basic synthetic")
        );
        let wanted = String::from_utf8(requests.last().unwrap().body.to_vec()).unwrap();
        assert!(wanted.contains(&format!("want {commit}")) && wanted.contains("deepen 1"));

        let error = remote(Some("other")).head(&state).await.unwrap_err();
        assert!(error.contains("no branch other"), "{error}");
        let closed = super::super::testing::state(&[]);
        assert!(main.head(&closed).await.is_err());
    }
}

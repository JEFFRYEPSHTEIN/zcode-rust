use std::{io, path::Path};

use crate::files::{self, Project};

#[derive(Clone, Copy, Debug)]
pub struct SearchLimits {
    pub max_file_bytes: u64,
    pub max_matches_per_file: usize,
    pub max_results: usize,
}

impl Default for SearchLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 128 * 1024,
            max_matches_per_file: 40,
            max_results: 200,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileMatch {
    pub path: &'static str,
    pub line: usize,
    pub text: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SearchReport {
    pub matches: Vec<FileMatch>,
    /// Matching lines in all readable files, including those over the limits.
    pub total: usize,
    /// Listed files that exist but are too large or cannot be read as text.
    pub skipped: Vec<&'static str>,
}

fn find_match(line: &str, folded_query: &str) -> Option<usize> {
    if folded_query.is_empty() {
        return None;
    }
    let mut folded_line = String::new();
    let mut source_offsets = Vec::new();
    for (source_offset, character) in line.chars().enumerate() {
        for folded in character.to_lowercase() {
            folded_line.push(folded);
            source_offsets.push(source_offset);
        }
    }
    let byte = folded_line.find(folded_query)?;
    let folded_offset = folded_line[..byte].chars().count();
    source_offsets.get(folded_offset).copied()
}

fn context(text: &str, offset: usize, query: &str) -> String {
    const RADIUS: usize = 100;
    let match_chars = query.chars().count().max(1);
    let chars: Vec<char> = text.chars().collect();
    let start = offset.saturating_sub(RADIUS);
    let end = (offset + match_chars + RADIUS).min(chars.len());
    let mut snippet = String::with_capacity((end - start).min(RADIUS * 3));
    if start > 0 {
        snippet.push('…');
    }
    snippet.extend(chars[start..end].iter());
    if end < chars.len() {
        snippet.push('…');
    }
    snippet
}

pub fn search_project(
    root: &Path,
    project: Project,
    query: &str,
    limits: SearchLimits,
) -> SearchReport {
    let mut report = SearchReport::default();
    let needle = query.trim();
    if needle.is_empty() || needle.chars().count() > 150 || limits.max_results == 0 {
        return report;
    }
    let folded_query: String = needle.chars().flat_map(char::to_lowercase).collect();

    for &file in project.files {
        let source = match files::read_with_limit(root, project, file, limits.max_file_bytes) {
            Ok(source) => source,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => {
                report.skipped.push(file);
                continue;
            }
        };
        let mut file_count = 0;
        for (line_index, text) in source.lines().enumerate() {
            let Some(offset) = find_match(text, &folded_query) else {
                continue;
            };
            report.total += 1;
            if file_count == limits.max_matches_per_file
                || report.matches.len() == limits.max_results
            {
                continue;
            }
            report.matches.push(FileMatch {
                path: file,
                line: line_index + 1,
                text: context(text, offset, needle),
            });
            file_count += 1;
        }
    }
    report
}

pub fn search(root: &Path, project_id: &str, query: &str) -> io::Result<SearchReport> {
    let project = files::project(project_id).ok_or(io::ErrorKind::NotFound)?;
    Ok(search_project(
        root,
        project,
        query,
        SearchLimits::default(),
    ))
}

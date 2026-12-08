//! Genius, the last place to look for a song's words.
//!
//! Spotify and LRCLIB miss much of German and newer rap; Genius rarely does.
//! Genius has no API for the words themselves, so they are read out of the
//! song's page. They carry no timing, and the page may change its markup:
//! any failure here is "no lyrics", never an error over LRCLIB's answer.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{
    Line, Lyrics, Query, REQUEST_TIMEOUT, cache_key, cached, clean_artist, clean_title,
    loose_match, normalize, previously_found, store,
};

pub(super) const SITE: &str = "https://genius.com";

/// The words of `query` from Genius, cached like Spotify's answers: found
/// words for a month, "none" for a week.
pub(super) async fn fetch(
    http: &reqwest::Client,
    site: &str,
    cache_dir: &Path,
    query: &Query,
) -> Option<Lyrics> {
    let path = cache_dir.join(format!("genius-{}.json", cache_key(query)));
    if let Some(answer) = cached(&path) {
        return answer;
    }
    match lookup(http, site, query).await {
        Ok(found) => {
            store(&path, &found);
            found
        }
        Err(error) => {
            log::debug!("genius lyrics unavailable: {error:#}");
            previously_found(&path)
        }
    }
}

async fn lookup(http: &reqwest::Client, site: &str, query: &Query) -> Result<Option<Lyrics>> {
    let title = clean_title(&query.title);
    let artist = clean_artist(&query.artist);
    if title.is_empty() || artist.is_empty() {
        return Ok(None);
    }
    let search: Search = http
        .get(format!("{site}/api/search/song"))
        .query(&[("q", format!("{title} {artist}"))])
        .header("Accept", "application/json")
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(reqwest::Error::without_url)
        .context("Genius search failed")?
        .json()
        .await
        .context("unexpected answer from Genius")?;
    let Some(song) = pick(search, &title, &artist) else {
        return Ok(None);
    };
    if song.instrumental {
        return Ok(Some(Lyrics {
            instrumental: true,
            ..Lyrics::default()
        }));
    }
    // Only a path on the same site; never a URL the answer names.
    if !song.path.starts_with('/') {
        return Ok(None);
    }
    let page = http
        .get(format!("{site}{}", song.path))
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(reqwest::Error::without_url)
        .context("Genius page failed")?
        .text()
        .await
        .context("unreadable Genius page")?;
    Ok(words(&page))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Search {
    response: SearchResponse,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SearchResponse {
    sections: Vec<Section>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Section {
    hits: Vec<Hit>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Hit {
    #[serde(rename = "type")]
    kind: String,
    result: Song,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Song {
    title: String,
    path: String,
    lyrics_state: String,
    instrumental: bool,
    primary_artist: Artist,
    artist_names: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Artist {
    name: String,
}

/// The first finished transcription by the playing artist whose title is the
/// playing title; failing an exact title, the first close one. Translations
/// and covers are filed under other artists and fall out.
fn pick(search: Search, title: &str, artist: &str) -> Option<Song> {
    let wanted = normalize(title);
    let mut close = None;
    for song in search
        .response
        .sections
        .into_iter()
        .flat_map(|section| section.hits)
        .filter(|hit| hit.kind == "song")
        .map(|hit| hit.result)
    {
        let by_artist = loose_match(&song.primary_artist.name, artist)
            || loose_match(&song.artist_names, artist);
        if song.lyrics_state != "complete" || !by_artist || !loose_match(&song.title, title) {
            continue;
        }
        if normalize(&clean_title(&song.title)) == wanted {
            return Some(song);
        }
        close.get_or_insert(song);
    }
    close
}

// ---- the page ---------------------------------------------------------------

const CONTAINER: &str = "data-lyrics-container=\"true\"";

/// The words on a Genius song page: every lyrics container in order, with
/// its contributor header and section labels such as "[Hook]" left out.
fn words(html: &str) -> Option<Lyrics> {
    let mut text = String::new();
    let mut rest = html;
    while let Some(at) = rest.find(CONTAINER) {
        let element = &rest[at..];
        let open = element.find('>')? + 1;
        let (inner, after) = element_body(&element[open..], "div")?;
        text.push_str(&to_text(inner));
        // Containers break where the page puts an ad, often mid-verse: a
        // new line, but no blank one.
        if !text.ends_with('\n') {
            text.push('\n');
        }
        rest = after;
    }
    let mut lines: Vec<Line> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with('[') && line.ends_with(']') {
            continue;
        }
        if line.is_empty() && lines.last().is_none_or(|last| last.text.is_empty()) {
            continue;
        }
        lines.push(Line {
            at_ms: None,
            text: line.to_string(),
        });
    }
    while lines.last().is_some_and(|last| last.text.is_empty()) {
        lines.pop();
    }
    (!lines.is_empty()).then_some(Lyrics {
        lines,
        synced: false,
        instrumental: false,
    })
}

/// The inside of an element whose opening tag ends where `html` starts, and
/// what follows its closing tag. Nested elements of the same name count.
fn element_body<'a>(html: &'a str, tag: &str) -> Option<(&'a str, &'a str)> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut depth = 1;
    let mut at = 0;
    loop {
        let next_close = at + html[at..].find(&close)?;
        match html[at..].find(&open).map(|found| at + found) {
            Some(next_open) if next_open < next_close => {
                let after = &html[next_open + open.len()..];
                if after.starts_with([' ', '>', '/', '\n', '\t']) {
                    depth += 1;
                }
                at = next_open + open.len();
            }
            _ => {
                depth -= 1;
                if depth == 0 {
                    return Some((&html[..next_close], &html[next_close + close.len()..]));
                }
                at = next_close + close.len();
            }
        }
    }
}

/// Text with line breaks for `<br>`, other tags dropped, and elements marked
/// as not part of the words skipped whole.
fn to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(lt) = rest.find('<') {
        out.push_str(&decode(&rest[..lt]));
        let Some(length) = rest[lt..].find('>') else {
            return out;
        };
        let tag = &rest[lt..=lt + length];
        rest = &rest[lt + length + 1..];
        let name = tag[1..]
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if name == "br" {
            out.push('\n');
        } else if !name.is_empty()
            && !tag.ends_with("/>")
            && tag.contains("data-exclude-from-selection=\"true\"")
            && let Some((_, after)) = element_body(rest, &name)
        {
            rest = after;
        }
    }
    out.push_str(&decode(rest));
    out
}

/// HTML character references: the named few a page escapes, and numbers.
fn decode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest
            .bytes()
            .take(12)
            .position(|byte| byte == b';')
            .and_then(|semi| {
                let character = match &rest[1..semi] {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "nbsp" => Some(' '),
                    entity => entity
                        .strip_prefix('#')
                        .and_then(|number| match number.strip_prefix(['x', 'X']) {
                            Some(hex) => u32::from_str_radix(hex, 16).ok(),
                            None => number.parse().ok(),
                        })
                        .and_then(char::from_u32),
                };
                character.map(|character| (character, semi + 1))
            });
        match decoded {
            Some((character, length)) => {
                out.push(character);
                rest = &rest[length..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = concat!(
        r#"<div id="lyrics-root"><div data-lyrics-container="true" class="Lyrics__Container">"#,
        r#"<div data-exclude-from-selection="true" class="LyricsHeader"><button><span>9 Contributors</span></button>"#,
        r#"<div><div><h2>Auge Lyrics</h2></div></div></div>"#,
        r#"[Songtext zu „Auge“]<br/><br/>[Intro]<br/><i>Hass</i><br/><br/>[Part 1: OG Keemo]<br/>"#,
        r#"Wenn ich fahr&#x27;, kommt er <a href="/x"><span>elegant &amp; leise</span></a><br/>"#,
        r#"</div><div class="Ad">Not words</div>"#,
        r#"<div data-lyrics-container="true" class="Lyrics__Container">Zweiter Teil<br/>Ende</div></div>"#,
    );

    #[test]
    fn a_page_gives_its_words_without_header_labels_or_markup() {
        let lyrics = words(PAGE).unwrap();
        let text: Vec<&str> = lyrics.lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            text,
            [
                "Hass",
                "",
                "Wenn ich fahr', kommt er elegant & leise",
                "Zweiter Teil",
                "Ende"
            ]
        );
        assert!(!lyrics.synced);
        assert!(lyrics.lines.iter().all(|line| line.at_ms.is_none()));
    }

    #[test]
    fn a_page_without_a_container_has_no_words() {
        assert_eq!(words("<html><body>Not found</body></html>"), None);
        assert_eq!(
            words(r#"<div data-lyrics-container="true"><br/></div>"#),
            None
        );
        assert_eq!(
            words(r#"<div data-lyrics-container="true">never closed"#),
            None
        );
    }

    #[test]
    fn references_decode_and_stray_ampersands_stay() {
        assert_eq!(decode("Tom &amp; Jerry"), "Tom & Jerry");
        assert_eq!(decode("&#228;&#xFC;&#X27;"), "äü'");
        assert_eq!(
            decode("A & B &unknown; Ünïcode &"),
            "A & B &unknown; Ünïcode &"
        );
        assert_eq!(decode("&#xD800;"), "&#xD800;");
    }

    fn search(json: &str) -> Search {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn the_playing_artists_exact_title_wins_over_translations_and_near_titles() {
        let found = search(
            r#"{"response":{"sections":[{"type":"song","hits":[
                {"type":"song","result":{"title":"Bazzazian - Rottweiler (English Translation)","path":"/t","lyrics_state":"complete","primary_artist":{"name":"Genius English Translations"},"artist_names":"Genius English Translations"}},
                {"type":"song","result":{"title":"Rottweiler Remix","path":"/near","lyrics_state":"complete","primary_artist":{"name":"Bazzazian"},"artist_names":"Bazzazian"}},
                {"type":"song","result":{"title":"Rottweiler","path":"/unfinished","lyrics_state":"unreleased","primary_artist":{"name":"Bazzazian"},"artist_names":"Bazzazian"}},
                {"type":"song","result":{"title":"Rottweiler","path":"/right","lyrics_state":"complete","primary_artist":{"name":"Bazzazian"},"artist_names":"Bazzazian, OG Keemo & Schmyt"}}
            ]}]}}"#,
        );
        assert_eq!(
            pick(found, "Rottweiler", "Bazzazian").unwrap().path,
            "/right"
        );
    }

    #[test]
    fn a_feature_finds_the_song_and_a_stranger_does_not() {
        let json = r#"{"response":{"sections":[{"hits":[
            {"type":"song","result":{"title":"Rottweiler","path":"/right","lyrics_state":"complete","primary_artist":{"name":"Bazzazian"},"artist_names":"Bazzazian, OG Keemo & Schmyt"}}
        ]}]}}"#;
        assert_eq!(
            pick(search(json), "Rottweiler", "OG Keemo").unwrap().path,
            "/right"
        );
        assert!(pick(search(json), "Rottweiler", "Someone Else").is_none());
        assert!(pick(search("{}"), "Rottweiler", "Bazzazian").is_none());
    }

    /// Asks genius.com for a song LRCLIB lacks:
    /// `cargo test --lib lyrics::genius -- --ignored`.
    #[tokio::test]
    #[ignore = "asks genius.com"]
    async fn genius_still_answers() {
        let http = crate::http::plain_builder()
            .user_agent(concat!("fastpotify/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap();
        let query = Query {
            artist: "OG Keemo".into(),
            title: "Auge".into(),
            album: "BERSERKER +".into(),
            duration_ms: 169_000,
        };
        let lyrics = lookup(&http, SITE, &query).await.unwrap().unwrap();
        assert!(lyrics.lines.len() > 20, "{lyrics:?}");
        assert!(
            lyrics
                .lines
                .iter()
                .all(|line| !line.text.contains('<') && !line.text.starts_with('['))
        );
    }
}

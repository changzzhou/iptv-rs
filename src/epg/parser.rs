//! Streaming EPG XML parser built on `quick-xml`.

use std::io::{BufReader, Read};

use anyhow::{Context, Result, bail};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};

/// A channel element parsed from one EPG source.
#[derive(Debug, Clone, Default)]
pub(crate) struct ParsedChannel {
    pub id: String,
    pub display_names: Vec<String>,
    pub icon: Option<String>,
}

/// A programme element parsed from one EPG source.
#[derive(Debug, Clone, Default)]
pub(crate) struct ParsedProgramme {
    pub channel: String,
    pub start: String,
    pub stop: String,
    pub title: String,
    pub desc: String,
    pub categories: Vec<String>,
}

/// All usable elements from one EPG source.
#[derive(Debug, Clone, Default)]
pub(crate) struct ParsedEpg {
    pub channels: Vec<ParsedChannel>,
    pub programmes: Vec<ParsedProgramme>,
    pub raw_channel_count: usize,
    pub raw_programme_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextField {
    DisplayName,
    Title,
    Desc,
    Category,
}

#[derive(Debug)]
struct ChannelBuilder {
    id: String,
    display_names: Vec<String>,
    icon: Option<String>,
}

#[derive(Debug)]
struct ProgrammeBuilder {
    channel: String,
    start: String,
    stop: String,
    title: String,
    desc: String,
    categories: Vec<String>,
}

/// Parses one EPG stream without ever materialising the XML document itself.
pub(crate) fn parse_epg_xml<R: Read>(reader: R, max_programmes: usize) -> Result<ParsedEpg> {
    let mut reader = Reader::from_reader(BufReader::new(reader));
    reader.config_mut().trim_text(true);
    reader.config_mut().expand_empty_elements = false;
    reader.config_mut().check_end_names = true;

    let mut output = ParsedEpg::default();
    let mut channel: Option<ChannelBuilder> = None;
    let mut programme: Option<ProgrammeBuilder> = None;
    let mut text_field: Option<TextField> = None;
    let mut text = String::new();
    let mut buffer = Vec::new();

    loop {
        let event = reader
            .read_event_into(&mut buffer)
            .context("failed to parse EPG XML")?;
        match event {
            Event::Start(element) => match element.local_name().as_ref() {
                b"channel" => {
                    let id = attribute(&reader, &element, "id")?.unwrap_or_default();
                    channel = Some(ChannelBuilder {
                        id,
                        display_names: Vec::new(),
                        icon: None,
                    });
                }
                b"icon" => {
                    if let Some(src) = attribute(&reader, &element, "src")? {
                        if !src.trim().is_empty() {
                            if let Some(channel) = channel.as_mut() {
                                channel.icon = Some(src);
                            }
                        }
                    }
                }
                b"display-name" => {
                    text_field = Some(TextField::DisplayName);
                    text.clear();
                }
                b"programme" => {
                    programme = Some(programme_from_element(&reader, &element)?);
                }
                b"title" => {
                    text_field = Some(TextField::Title);
                    text.clear();
                }
                b"desc" => {
                    text_field = Some(TextField::Desc);
                    text.clear();
                }
                b"category" => {
                    text_field = Some(TextField::Category);
                    text.clear();
                }
                _ => {}
            },
            Event::Empty(element) => match element.local_name().as_ref() {
                b"icon" => {
                    if let Some(src) = attribute(&reader, &element, "src")? {
                        if !src.trim().is_empty() {
                            if let Some(channel) = channel.as_mut() {
                                channel.icon = Some(src);
                            }
                        }
                    }
                }
                b"channel" => {
                    let id = attribute(&reader, &element, "id")?.unwrap_or_default();
                    output.raw_channel_count += 1;
                    output.channels.push(ParsedChannel {
                        id,
                        display_names: Vec::new(),
                        icon: None,
                    });
                }
                b"programme" => {
                    let parsed = programme_from_element(&reader, &element)?;
                    output.raw_programme_count += 1;
                    if output.raw_programme_count > max_programmes {
                        bail!(
                            "EPG source contains more than {max_programmes} programmes (limit rejected)"
                        );
                    }
                    output.programmes.push(ParsedProgramme {
                        channel: parsed.channel,
                        start: parsed.start,
                        stop: parsed.stop,
                        title: parsed.title,
                        desc: parsed.desc,
                        categories: parsed.categories,
                    });
                }
                _ => {}
            },
            Event::Text(value) => {
                if text_field.is_some() {
                    text.push_str(&value.unescape().context("invalid EPG text entity")?);
                }
            }
            Event::CData(value) => {
                if text_field.is_some() {
                    text.push_str(&String::from_utf8_lossy(value.as_ref()));
                }
            }
            Event::End(element) => {
                if let Some(field) = text_field.take() {
                    let value = text.trim().to_string();
                    match element.local_name().as_ref() {
                        b"display-name" if field == TextField::DisplayName => {
                            if let Some(channel) = channel.as_mut() {
                                if !value.is_empty() {
                                    channel.display_names.push(value);
                                }
                            }
                        }
                        b"title" if field == TextField::Title => {
                            if let Some(programme) = programme.as_mut() {
                                programme.title = value;
                            }
                        }
                        b"desc" if field == TextField::Desc => {
                            if let Some(programme) = programme.as_mut() {
                                programme.desc = value;
                            }
                        }
                        b"category" if field == TextField::Category => {
                            if let Some(programme) = programme.as_mut() {
                                if !value.is_empty() {
                                    programme.categories.push(value);
                                }
                            }
                        }
                        _ => {}
                    }
                    text.clear();
                }

                match element.local_name().as_ref() {
                    b"channel" => {
                        if let Some(channel) = channel.take() {
                            output.raw_channel_count += 1;
                            output.channels.push(ParsedChannel {
                                id: channel.id,
                                display_names: channel.display_names,
                                icon: channel.icon,
                            });
                        }
                    }
                    b"programme" => {
                        if let Some(programme) = programme.take() {
                            output.raw_programme_count += 1;
                            if output.raw_programme_count > max_programmes {
                                bail!(
                                    "EPG source contains more than {max_programmes} programmes (limit rejected)"
                                );
                            }
                            output.programmes.push(ParsedProgramme {
                                channel: programme.channel,
                                start: programme.start,
                                stop: programme.stop,
                                title: programme.title,
                                desc: programme.desc,
                                categories: programme.categories,
                            });
                        }
                    }
                    _ => {}
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }

    Ok(output)
}

fn programme_from_element<R: Read>(
    reader: &Reader<R>,
    element: &BytesStart<'_>,
) -> Result<ProgrammeBuilder> {
    Ok(ProgrammeBuilder {
        channel: attribute(reader, element, "channel")?.unwrap_or_default(),
        start: attribute(reader, element, "start")?.unwrap_or_default(),
        stop: attribute(reader, element, "stop")?.unwrap_or_default(),
        title: String::new(),
        desc: String::new(),
        categories: Vec::new(),
    })
}

fn attribute<R: Read>(
    reader: &Reader<R>,
    element: &BytesStart<'_>,
    name: &str,
) -> Result<Option<String>> {
    for attr in element.attributes().with_checks(false) {
        let attr = attr.context("invalid EPG XML attribute")?;
        if attr.key.as_ref().eq_ignore_ascii_case(name.as_bytes()) {
            let value = attr
                .decode_and_unescape_value(reader.decoder())
                .with_context(|| format!("invalid EPG XML attribute {name}"))?;
            return Ok(Some(value.into_owned()));
        }
    }
    Ok(None)
}

use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

#[derive(Default)]
pub(crate) struct Element {
    pub(crate) name: String,
    pub(crate) qualified_name: String,
    pub(crate) attributes: Vec<(String, String)>,
    pub(crate) children: Vec<Element>,
    pub(crate) text: String,
}

impl Element {
    fn open(start: &BytesStart<'_>) -> std::result::Result<Element, String> {
        let mut attributes = Vec::new();
        for attribute in start.attributes() {
            let attribute = attribute.map_err(|e| e.to_string())?;
            let value = attribute
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|e| e.to_string())?;
            attributes.push((attribute.key.as_ref().to_string(), value.into_owned()));
        }
        Ok(Element {
            name: start.local_name().as_ref().to_string(),
            qualified_name: start.name().as_ref().to_string(),
            attributes,
            children: Vec::new(),
            text: String::new(),
        })
    }

    pub(crate) fn child(&self, name: &str) -> Option<&Element> {
        self.children.iter().find(|child| child.name == name)
    }

    pub(crate) fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> {
        self.children.iter().filter(move |child| child.name == name)
    }

    pub(crate) fn child_ignoring_case(&self, name: &str) -> Option<&Element> {
        self.children
            .iter()
            .find(|child| child.name.eq_ignore_ascii_case(name))
    }

    pub(crate) fn path_ignoring_case(&self, path: &str) -> Option<&Element> {
        path.split('.')
            .try_fold(self, |element, name| element.child_ignoring_case(name))
    }

    pub(crate) fn descendant_ignoring_case(&self, name: &str) -> Option<&Element> {
        if self.name.eq_ignore_ascii_case(name) {
            return Some(self);
        }
        self.children
            .iter()
            .find_map(|child| child.descendant_ignoring_case(name))
    }

    pub(crate) fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| {
                key.rsplit_once(':')
                    .map_or(key.as_str(), |(_, local)| local)
                    == name
            })
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn qualified_attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

const MAX_ELEMENT_DEPTH: usize = 256;

pub(crate) fn parse_xml(xml: &str) -> std::result::Result<Element, String> {
    let mut reader = Reader::from_str(xml);
    let mut open = vec![Element::default()];
    loop {
        let event = reader
            .read_event()
            .map_err(|e| format!("xml at byte {}: {e}", reader.error_position()))?;
        let current = open.last_mut().expect("the document holder stays open");
        match event {
            Event::Start(start) => {
                // dropping and reading the element tree recurse once per level, so deeper files overflow the stack
                if open.len() > MAX_ELEMENT_DEPTH {
                    return Err(format!(
                        "elements nest more than {MAX_ELEMENT_DEPTH} levels deep at byte {}",
                        reader.buffer_position()
                    ));
                }
                open.push(Element::open(&start)?)
            }
            Event::Empty(start) => current.children.push(Element::open(&start)?),
            Event::End(_) => {
                let closed = open
                    .pop()
                    .expect("quick-xml matches every end tag with its start tag");
                open.last_mut()
                    .expect("quick-xml matches every end tag with its start tag")
                    .children
                    .push(closed);
            }
            Event::Text(text) => current.text.push_str(&text.xml10_content()),
            Event::CData(data) => current.text.push_str(&data.xml10_content()),
            Event::GeneralRef(reference) => {
                match reference.resolve_char_ref().map_err(|e| e.to_string())? {
                    Some(character) => current.text.push(character),
                    None => current.text.push_str(
                        resolve_predefined_entity(&reference)
                            .ok_or_else(|| format!("unknown entity &{};", &*reference))?,
                    ),
                }
            }
            Event::Eof => break,
            Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_) => {}
        }
    }
    // quick-xml reaches the end of a truncated file without an error
    if open.len() > 1 {
        let unclosed = open.last().expect("more than one element is open");
        return Err(format!("the file ends inside <{}>", unclosed.name));
    }
    Ok(open.pop().expect("the document holder stays open"))
}

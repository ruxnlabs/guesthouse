//! A package's AppxManifest.xml, read as far as the C# read it with XmlDocument: elements by their
//! qualified or local name, their attributes, their parent's local name and their text.

#[derive(Debug, Default, Clone)]
pub struct Element {
    pub name: String,
    pub attributes: Vec<(String, String)>,
    pub children: Vec<Node>,
}

#[derive(Debug, Clone)]
pub enum Node {
    Element(Element),
    Text(String),
}

impl Element {
    /// The name without its prefix.
    pub fn local_name(&self) -> &str {
        self.name.rsplit(':').next().unwrap_or(&self.name)
    }

    /// An attribute by its qualified name.
    pub fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    pub fn elements(&self) -> impl Iterator<Item = &Element> {
        self.children.iter().filter_map(|node| match node {
            Node::Element(element) => Some(element),
            Node::Text(_) => None,
        })
    }

    /// The text of everything inside, as InnerText gives it.
    pub fn inner_text(&self) -> String {
        let mut text = String::new();
        for node in &self.children {
            match node {
                Node::Text(part) => text.push_str(part),
                Node::Element(element) => text.push_str(&element.inner_text()),
            }
        }
        text
    }

    /// Every element inside, in document order, with its parent: as GetElementsByTagName walks them.
    pub fn descendants(&self) -> Vec<(&Element, &Element)> {
        let mut found = Vec::new();
        for child in self.elements() {
            found.push((child, self));
            found.extend(child.descendants());
        }
        found
    }
}

/// A document: a root whose one element child is the document's element.
pub struct Document {
    root: Element,
}

impl Document {
    /// The elements of a name, by qualified name, or all of them for "*", each with its parent.
    pub fn by_tag(&self, name: &str) -> Vec<(&Element, &Element)> {
        self.root
            .descendants()
            .into_iter()
            .filter(|(element, _)| name == "*" || element.name == name)
            .collect()
    }
}

/// The document, or None for one that is not well formed as far as this reader looks.
pub fn parse(text: &str) -> Option<Document> {
    let mut reader = Reader { text, at: 0 };
    let mut stack: Vec<Element> = vec![Element::default()];
    while reader.at < text.len() {
        let rest = &text[reader.at..];
        if rest.starts_with("<?") {
            reader.skip_past("?>")?;
        } else if rest.starts_with("<!--") {
            reader.skip_past("-->")?;
        } else if rest.starts_with("<![CDATA[") {
            reader.at += "<![CDATA[".len();
            let end = text[reader.at..].find("]]>")?;
            let part = text[reader.at..reader.at + end].to_owned();
            reader.at += end + 3;
            stack.last_mut()?.children.push(Node::Text(part));
        } else if rest.starts_with("<!") {
            reader.skip_past(">")?;
        } else if rest.starts_with("</") {
            reader.at += 2;
            let name = reader.name();
            reader.space();
            if !text[reader.at..].starts_with('>') {
                return None;
            }
            reader.at += 1;
            let element = stack.pop()?;
            if element.name != name || stack.is_empty() {
                return None;
            }
            stack.last_mut()?.children.push(Node::Element(element));
        } else if rest.starts_with('<') {
            reader.at += 1;
            let mut element = Element { name: reader.name(), ..Element::default() };
            if element.name.is_empty() {
                return None;
            }
            loop {
                reader.space();
                let rest = &text[reader.at..];
                if rest.starts_with("/>") {
                    reader.at += 2;
                    stack.last_mut()?.children.push(Node::Element(element));
                    break;
                }
                if rest.starts_with('>') {
                    reader.at += 1;
                    stack.push(element);
                    break;
                }
                let key = reader.name();
                if key.is_empty() {
                    return None;
                }
                reader.space();
                if !text[reader.at..].starts_with('=') {
                    return None;
                }
                reader.at += 1;
                reader.space();
                let quote = text[reader.at..].chars().next().filter(|c| *c == '"' || *c == '\'')?;
                reader.at += 1;
                let end = text[reader.at..].find(quote)?;
                let value = unescape(&text[reader.at..reader.at + end])?;
                reader.at += end + 1;
                element.attributes.push((key, value));
            }
        } else {
            let end = rest.find('<').unwrap_or(rest.len());
            let part = unescape(&rest[..end])?;
            reader.at += end;
            // White space alone is no text, as XmlDocument keeps none by default.
            if !part.trim().is_empty() {
                stack.last_mut()?.children.push(Node::Text(part));
            }
        }
    }
    if stack.len() != 1 {
        return None;
    }
    let root = stack.pop()?;
    (root.elements().count() == 1).then_some(Document { root })
}

struct Reader<'a> {
    text: &'a str,
    at: usize,
}

impl Reader<'_> {
    fn skip_past(&mut self, end: &str) -> Option<()> {
        let found = self.text[self.at..].find(end)?;
        self.at += found + end.len();
        Some(())
    }

    fn space(&mut self) {
        let rest = &self.text[self.at..];
        self.at += rest.len() - rest.trim_start_matches([' ', '\t', '\r', '\n']).len();
    }

    fn name(&mut self) -> String {
        let rest = &self.text[self.at..];
        let end =
            rest.find(|c: char| c.is_whitespace() || matches!(c, '>' | '/' | '=')).unwrap_or(rest.len());
        self.at += end;
        rest[..end].to_owned()
    }
}

/// Text with its entities and character references read.
pub fn unescape(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let end = rest[at..].find(';')? + at;
        let entity = &rest[at + 1..end];
        let one = match entity {
            "lt" => '<',
            "gt" => '>',
            "amp" => '&',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let code = if let Some(hex) = entity.strip_prefix("#x") {
                    u32::from_str_radix(hex, 16).ok()?
                } else {
                    entity.strip_prefix('#')?.parse::<u32>().ok()?
                };
                char::from_u32(code)?
            }
        };
        out.push(one);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

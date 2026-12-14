/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Search of the text of a document, asked for by the embedder. It runs no script and
//! leaves nothing in the page but the selection on the match shown.
//!
//! Every search reads the document again, so nothing has to be kept up to date while the
//! page changes: the embedder says which match it was on and gets the one it asked for.

use embedder_traits::{FindInPageRequest, FindInPageResult, FindInPageStep};
use html5ever::local_name;
use js::context::JSContext;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::codegen::GenericBindings::ElementBinding::ScrollLogicalPosition;
use script_bindings::codegen::GenericBindings::NodeBinding::NodeMethods;
use script_bindings::codegen::GenericBindings::SelectionBinding::SelectionMethods;
use script_bindings::codegen::GenericBindings::WindowBinding::ScrollBehavior;
use script_bindings::inheritance::Castable;
use script_bindings::root::DomRoot;
use style::computed_values::visibility::T as Visibility;
use style::values::specified::box_::DisplayOutside;

use crate::dom::characterdata::CharacterData;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::Node;
use crate::dom::range::Range;
use crate::dom::scrolling_box::{ScrollAxisState, ScrollRequirement};
use crate::dom::text::Text;

/// Stands between the text of two blocks, so that no match goes across them.
const BOUNDARY: char = '\0';

/// The visible text of a document, as it is searched.
#[derive(Default)]
struct PageText {
    /// The text with its blanks collapsed and its letters folded, see [`fold`].
    letters: Vec<char>,
    /// Where each letter is in its node, in UTF-16 code units.
    offsets: Vec<u32>,
    /// Each text node, with the index in `letters` of the first letter that is its own.
    nodes: Vec<(usize, DomRoot<Node>)>,
}

impl PageText {
    /// Read the text of `document` that is being rendered, in tree order.
    fn read(document: &Document) -> Self {
        let mut text = Self::default();
        let mut last_block = None;
        let root = document.upcast::<Node>();
        for node in root.traverse_preorder(ShadowIncluding::Yes) {
            if node
                .downcast::<Element>()
                .is_some_and(|element| element.local_name() == &local_name!("br"))
            {
                text.end_block();
                continue;
            }
            let Some(characters) = node.downcast::<Text>() else {
                continue;
            };
            let Some(parent) = parent_element(&node) else {
                continue;
            };
            let visible = parent.upcast::<Node>().is_being_rendered_or_delegates_rendering(None) &&
                parent.style_without_reflow().is_some_and(|style| {
                    style.get_inherited_box().visibility == Visibility::Visible
                });
            if !visible {
                continue;
            }
            let block = containing_block(parent);
            if last_block != block {
                text.end_block();
                last_block = block;
            }
            text.push_node(&node, &characters.upcast::<CharacterData>().data());
        }
        text
    }

    fn end_block(&mut self) {
        if self.letters.last().is_some_and(|last| *last != BOUNDARY) {
            self.letters.push(BOUNDARY);
            self.offsets.push(0);
        }
    }

    fn push_node(&mut self, node: &Node, data: &str) {
        self.nodes
            .push((self.letters.len(), DomRoot::from_ref(node)));
        let mut offset = 0;
        for character in data.chars() {
            let here = offset;
            offset += character.len_utf16() as u32;
            let letter = fold(character);
            // Blanks are one whatever the source holds, as the page shows them.
            let after_blank = self
                .letters
                .last()
                .is_none_or(|last| matches!(*last, ' ' | BOUNDARY));
            if letter == ' ' && after_blank {
                continue;
            }
            self.letters.push(letter);
            self.offsets.push(here);
        }
    }

    /// The node the letter at `index` is in, and where in it.
    fn position(&self, index: usize) -> Option<(&DomRoot<Node>, u32)> {
        let after = self.nodes.partition_point(|(start, _)| *start <= index);
        let (_, node) = self.nodes.get(after.checked_sub(1)?)?;
        Some((node, *self.offsets.get(index)?))
    }

    /// Where `wanted`, already folded, starts. Matches do not overlap.
    fn matches(&self, wanted: &[char]) -> Vec<usize> {
        let Some(first) = wanted.first() else {
            return Vec::new();
        };
        let mut found = Vec::new();
        let mut index = 0;
        while index + wanted.len() <= self.letters.len() {
            if self.letters[index] == *first && self.letters[index..].starts_with(wanted) {
                found.push(index);
                index += wanted.len();
            } else {
                index += 1;
            }
        }
        found
    }
}

/// The element `node` is laid out in: its parent, or the host of the shadow tree it is at
/// the top of.
fn parent_element(node: &Node) -> Option<DomRoot<Element>> {
    node.inclusive_ancestors(ShadowIncluding::Yes)
        .find_map(DomRoot::downcast::<Element>)
}

/// The nearest element around `element`, itself included, that is not laid out in a line
/// with what is around it.
fn containing_block(element: DomRoot<Element>) -> Option<DomRoot<Element>> {
    element
        .upcast::<Node>()
        .inclusive_ancestors(ShadowIncluding::Yes)
        .filter_map(DomRoot::downcast::<Element>)
        .find(|element| {
            element
                .style_without_reflow()
                .is_some_and(|style| style.get_box().display.outside() != DisplayOutside::Inline)
        })
}

/// `character` as it is compared: without case, without the accents of Latin letters, and
/// every blank as a space.
fn fold(character: char) -> char {
    if character.is_whitespace() {
        return ' ';
    }
    let lower = character.to_lowercase().next().unwrap_or(character);
    match lower {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'č' => 'c',
        'ď' | 'đ' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ė' | 'ę' | 'ě' => 'e',
        'ğ' => 'g',
        'ì' | 'í' | 'î' | 'ï' | 'ī' | 'į' => 'i',
        'ł' | 'ľ' => 'l',
        'ñ' | 'ń' | 'ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ő' => 'o',
        'ř' => 'r',
        'ś' | 'ş' | 'š' | 'ș' => 's',
        'ť' | 'ţ' | 'ț' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' => 'u',
        'ý' | 'ÿ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        '\u{2018}' | '\u{2019}' => '\'',
        '\u{201c}' | '\u{201d}' => '"',
        '\u{2010}' | '\u{2011}' => '-',
        other => other,
    }
}

impl Document {
    /// Look for a text in the document, select the match asked for and bring it into view.
    pub(crate) fn find_in_page(
        &self,
        cx: &mut JSContext,
        request: FindInPageRequest,
    ) -> FindInPageResult {
        let mut wanted: Vec<char> = Vec::new();
        for letter in request.text.chars().map(fold) {
            if letter != ' ' || wanted.last() != Some(&' ') {
                wanted.push(letter);
            }
        }
        let none = FindInPageResult {
            text: request.text.clone(),
            count: 0,
            current: None,
        };
        let Some(selection) = self.GetSelection(cx) else {
            return none;
        };
        // Brings style and layout up to date for what follows.
        if let Some(root) = self.GetDocumentElement() {
            root.upcast::<Node>().border_box();
        }
        let text = PageText::read(self);
        let found = text.matches(&wanted);
        if found.is_empty() {
            if !wanted.is_empty() {
                selection.RemoveAllRanges(cx.no_gc());
            }
            return none;
        }

        let count = found.len();
        let current = match request.step {
            FindInPageStep::First => 0,
            FindInPageStep::After(index) => (index + 1) % count,
            FindInPageStep::Before(index) => index.min(count).checked_sub(1).unwrap_or(count - 1),
        };
        let last = found[current] + wanted.len() - 1;
        if let Some(((start, start_offset), (end, _))) =
            text.position(found[current]).zip(text.position(last))
        {
            // The match ends where the next letter starts, or with the node.
            let end_offset = text
                .position(last + 1)
                .filter(|(node, _)| *node == end && text.letters[last + 1] != BOUNDARY)
                .map_or(end.len(), |(_, offset)| offset);
            self.show_match(cx, &selection, start, start_offset, end, end_offset);
        }
        FindInPageResult {
            text: request.text,
            count,
            current: Some(current),
        }
    }

    fn show_match(
        &self,
        cx: &mut JSContext,
        selection: &crate::dom::selection::Selection,
        start: &Node,
        start_offset: u32,
        end: &Node,
        end_offset: u32,
    ) {
        if let Err(error) = selection.SetBaseAndExtent(cx, start, start_offset, end, end_offset) {
            log::warn!("Could not select what was found in the page: {error:?}");
        }
        let Some(element) = parent_element(start) else {
            return;
        };
        // A range cannot go from one tree to another, as from a shadow tree to the document:
        // then the element the match starts in is brought into view.
        let rect = (start.GetRootNode(&Default::default()) == end.GetRootNode(&Default::default()))
            .then(|| {
                let range = Range::new(cx, self, start, start_offset, end, end_offset);
                range.bounding_rect()
            });
        let origin = element
            .upcast::<Node>()
            .content_box()
            .unwrap_or_default()
            .origin;
        element.scroll_into_view_with_options(
            cx,
            ScrollBehavior::Instant,
            ScrollAxisState::new_always_scroll_position(ScrollLogicalPosition::Center),
            ScrollAxisState {
                position: ScrollLogicalPosition::Nearest,
                requirement: ScrollRequirement::IfNotVisible,
            },
            None,
            rect.map(|rect| rect.translate(-origin.to_vector())),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(of: &str) -> PageText {
        let letters: Vec<char> = of.chars().map(fold).collect();
        PageText {
            offsets: (0..letters.len() as u32).collect(),
            letters,
            nodes: Vec::new(),
        }
    }

    fn folded(of: &str) -> Vec<char> {
        of.chars().map(fold).collect()
    }

    #[test]
    fn case_and_accents_do_not_matter() {
        assert_eq!(text("Una canción").matches(&folded("CANCION")), vec![4]);
        assert_eq!(text("año ano").matches(&folded("año")), vec![0, 4]);
    }

    #[test]
    fn matches_do_not_overlap_nor_cross_blocks() {
        assert_eq!(text("aaaa").matches(&folded("aa")), vec![0, 2]);
        assert!(text("one\0two").matches(&folded("onetwo")).is_empty());
        assert!(text("one").matches(&[]).is_empty());
    }
}

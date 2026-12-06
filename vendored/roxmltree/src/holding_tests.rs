// Added for xberg (see ../NOTICE.md): the holding allowance and the unchanged tree.
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use xberg_document_budget::{holding_left, with_budget, Overrun};

use crate::{Document, Error};

fn samples() -> Vec<String> {
    alloc::vec![
        String::from("<a b='1' c=\"x&amp;y\"><b>t1</b>&lt;x&gt;<![CDATA[c\r\nd]]>tail&#x20;end<?pi v?><!--c--></a>"),
        String::from("<r xmlns='u' xmlns:p='v'><p:e p:a='1'/><e a='2\r\n3'/><p:e/></r>"),
        // Text full of `=`, the shape the old up-front sizing over-reserved for.
        format!("<doc>{}</doc>", "k=v ".repeat(10_000)),
        format!("{}x{}", "<e a='&#65;'>".repeat(300), "</e>".repeat(300)),
    ]
}

fn tree(xml: &str) -> String {
    format!("{:?}", Document::parse(xml).unwrap())
}

/// The smallest allowance that admits `xml`: the parse succeeds there and failed one byte below.
fn smallest_allowance(xml: &str) -> u64 {
    let parses = |holding: u64| with_budget(None, Some(holding), || Document::parse(xml).is_ok()).0;
    let (mut low, mut high) = (0u64, 1u64 << 26);
    while low < high {
        let mid = (low + high) / 2;
        if parses(mid) {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    low
}

#[test]
fn the_same_input_gives_the_same_tree_as_the_original() {
    for xml in samples() {
        let original = format!("{:?}", upstream::Document::parse(&xml).unwrap());
        assert_eq!(tree(&xml), original, "without an allowance");
        let (counted, overrun) = with_budget(None, Some(u64::MAX), || tree(&xml));
        assert_eq!(counted, original, "under an allowance");
        assert_eq!(overrun, None);
    }
}

#[test]
fn the_tree_is_charged_while_it_lives_and_returned_with_it() {
    let xml = &samples()[0];
    let ((), overrun) = with_budget(None, Some(1 << 20), || {
        let doc = Document::parse(xml).unwrap();
        assert!(holding_left().unwrap().unwrap() < 1 << 20, "the tree holds part of the allowance");
        drop(doc);
        assert_eq!(holding_left().unwrap(), Some(1 << 20), "dropping the tree returns all of it");
    });
    assert_eq!(overrun, None);
}

/// One byte short of what a document needs is its holding limit, remembered as the overrun; at
/// exactly that allowance the original tree is built.
#[test]
fn past_the_allowance_is_a_holding_limit() {
    for xml in samples() {
        let needed = smallest_allowance(&xml);
        let (built, overrun) = with_budget(None, Some(needed), || tree(&xml));
        assert_eq!(built, format!("{:?}", upstream::Document::parse(&xml).unwrap()));
        assert_eq!(overrun, None);
        let (short, overrun) = with_budget(None, Some(needed - 1), || Document::parse(&xml).map(|_| ()));
        assert_eq!(short, Err(Error::HoldingLimitReached));
        assert_eq!(overrun, Some(Overrun::Holding));
    }
}

/// `=` in text no longer reserves an attribute slot each before parsing: what the document needs
/// follows the tree it builds, far below the old up-front reservation.
#[test]
fn equals_in_text_do_not_reserve_attributes() {
    let xml = &samples()[2];
    let old_reservation = 10_000 * core::mem::size_of::<crate::AttributeData>() as u64;
    let needed = smallest_allowance(xml);
    assert!(needed * 10 < old_reservation, "needs {needed}, the old sizing reserved {old_reservation}");
}

/// An allocation the allocator refuses is not the document's limit.
#[test]
fn an_allocator_refusal_is_not_a_limit() {
    let refused = Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err();
    let error = crate::parse::grow_error(xberg_document_budget::GrowError::Alloc(refused));
    assert_eq!(error, Error::AllocationFailed);
}

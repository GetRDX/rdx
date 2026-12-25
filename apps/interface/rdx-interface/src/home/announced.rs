//! The words of the Computers page's ambient live region ("14 computers", "Paired with …"):
//! which of the words last given the region may be drawn in it.
//!
//! A sheet or the Welcome hides the window's content from accessibility while it is open, and
//! the content returns when it closes. An adapter announces a live node as it is added, so the
//! region must stay out of what is hidden (it is drawn beside the content), and it must not take
//! words while a sheet covers the window either: a sheet opening and closing over an unchanged
//! list says nothing, words that arrived under a sheet (the count at launch, behind the Welcome)
//! are said once, as it closes, and a count that changed meanwhile is said as its new words.

/// The words last given the region and the words it carries.
#[derive(Default)]
pub struct Announced {
    /// The latest words given, whatever covered the window then.
    given: Option<String>,
    /// What the region carries: the words given as of the last drawing that nothing covered.
    drawn: Option<String>,
}

impl Announced {
    /// New words for the region: the latest "computers found" or "Paired with …".
    pub fn give(&mut self, words: String) {
        self.given = Some(words);
    }

    /// The words the region carries in this drawing. A drawing that nothing covers takes the
    /// latest words given; one that a sheet or the Welcome covers (`is_covered`) keeps the words
    /// the region already has.
    pub fn draw(&mut self, is_covered: bool) -> Option<&str> {
        if !is_covered {
            self.drawn.clone_from(&self.given);
        }
        self.drawn.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_that_arrive_behind_a_cover_are_drawn_only_once_it_closes() {
        let mut announced = Announced::default();
        announced.give("14 computers".to_owned());
        assert_eq!(announced.draw(true), None);
        assert_eq!(announced.draw(true), None);
        assert_eq!(announced.draw(false), Some("14 computers"));
    }

    #[test]
    fn a_cover_over_unchanged_words_leaves_the_region_as_it_is() {
        let mut announced = Announced::default();
        announced.give("14 computers".to_owned());
        assert_eq!(announced.draw(false), Some("14 computers"));
        assert_eq!(announced.draw(true), Some("14 computers"));
        assert_eq!(announced.draw(false), Some("14 computers"));
    }

    #[test]
    fn words_that_change_under_a_cover_reach_the_region_as_it_closes_and_only_the_last_do() {
        let mut announced = Announced::default();
        announced.give("14 computers".to_owned());
        assert_eq!(announced.draw(false), Some("14 computers"));
        announced.give("15 computers".to_owned());
        announced.give("Paired with Studio".to_owned());
        assert_eq!(announced.draw(true), Some("14 computers"));
        assert_eq!(announced.draw(false), Some("Paired with Studio"));
    }
}

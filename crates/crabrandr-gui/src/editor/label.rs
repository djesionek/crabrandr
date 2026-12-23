//! What of an output's label fits inside its box on the canvas.
//!
//! Each line of a label has shorter forms: a list of names breaks into one name a line, a
//! name such as `DisplayPort-1` into its two words, a
//! resolution such as `2560x1440 as 1440x2560` breaks into two lines and then becomes the
//! size as shown, and [`CARRIED_MARK`](super::CARRIED_MARK) breaks and then says less. A
//! line none of whose forms fits is left out, and the names go last.

/// The room of a line for its text size.
const LINE: f32 = 1.35;
/// The room kept free between the text and each edge of the box: its outline, the
/// selection's included, and what a scale factor adds to a width by rounding.
pub const PADDING: f32 = 4.0;
/// The smallest text.
const SMALLEST: f32 = 10.0;

/// One line as it is written.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub text: String,
    pub size: f32,
    /// One of the names.
    pub name: bool,
}

impl Line {
    /// The height it takes.
    pub fn room(&self) -> f32 {
        self.size * LINE
    }
}

/// The height all of `lines` take.
pub fn height(lines: &[Line]) -> f32 {
    lines.iter().map(Line::room).sum()
}

type Form = Vec<Line>;

fn form(texts: impl IntoIterator<Item = String>, size: f32, name: bool) -> Form {
    texts
        .into_iter()
        .map(|text| Line { text, size, name })
        .collect()
}

/// A name made of two words, as `DisplayPort-1`, broken between them.
fn words(name: &str) -> Option<[String; 2]> {
    let letters: Vec<(usize, char)> = name.char_indices().collect();
    let at = letters.windows(3).find_map(|w| {
        (w[0].1.is_lowercase() && w[1].1.is_lowercase() && w[2].1.is_uppercase()).then_some(w[2].0)
    })?;
    Some([name[..at].to_owned(), name[at..].to_owned()])
}

/// The forms of the first line, the names, the best first. `fits` tells whether a line is
/// narrow enough.
fn names(line: &str, size: f32, fits: impl Fn(&Line) -> bool) -> Vec<Form> {
    let each: Vec<String> = line
        .split_inclusive(", ")
        .map(str::trim_end)
        .map(str::to_owned)
        .collect();
    let mut forms = Vec::new();
    // Smaller step by step before the name has to be left out.
    let mut sizes = vec![size, 14.0f32.min(size), 12.0f32.min(size), SMALLEST];
    sizes.dedup();
    for &size in &sizes {
        forms.push(form([line.to_owned()], size, true));
        if each.len() > 1 {
            forms.push(form(each.clone(), size, true));
        }
    }
    // Only where even the smallest whole names are too wide: one name a line, and each that
    // is still too wide broken between its words, its comma kept.
    for &size in &sizes {
        let broken = each.iter().flat_map(|name| {
            let whole = form([name.clone()], size, true);
            match words(name) {
                Some(words) if !fits(&whole[0]) => form(words, size, true),
                _ => whole,
            }
        });
        forms.push(broken.collect());
    }
    forms
}

/// The forms of a line below the names, the best first: at this size, then the smallest.
fn details(line: &str, size: f32) -> Vec<Form> {
    let texts: Vec<Vec<String>> = if line == super::CARRIED_MARK.trim_start() {
        vec![
            vec![line.to_owned()],
            vec!["edits kept,".to_owned(), "not applied".to_owned()],
            vec!["not applied".to_owned()],
        ]
    } else if let Some((mode, shown)) = line.split_once(" as ") {
        vec![
            vec![line.to_owned()],
            vec![mode.to_owned(), format!("as {shown}")],
            vec![shown.to_owned()],
        ]
    } else {
        vec![vec![line.to_owned()]]
    };
    let mut sizes = vec![size, SMALLEST];
    sizes.dedup();
    sizes
        .into_iter()
        .flat_map(|size| texts.iter().map(move |t| form(t.clone(), size, false)))
        .collect()
}

/// The lines of the label `content` to write in a box of `width` by `height`, with `measure`
/// telling the width of a line. None of them is wider than the box, and together they are no
/// higher, [`PADDING`] taken off on every side.
pub fn fit(
    content: &str,
    (width, height): (f32, f32),
    measure: impl Fn(&Line) -> f32,
) -> Vec<Line> {
    let (width, room) = (width - 2.0 * PADDING, height - 2.0 * PADDING);
    let name = (height / 6.0).clamp(SMALLEST, 17.0);
    let small = (name - 3.0).max(SMALLEST);
    let narrow = |mut forms: Vec<Form>| {
        forms.retain(|form| form.iter().all(|line| measure(line) <= width));
        forms
    };
    let mut lines = content.lines();
    let first = narrow(names(lines.next().unwrap_or_default(), name, |line| {
        measure(line) <= width
    }));
    // No line below is larger than the names; lower boxes take these down before the names.
    let size = first
        .first()
        .and_then(|form| form.first())
        .map_or(small, |line| line.size.min(small));
    // The forms of each line that are narrow enough; the one shown is the first left.
    let mut blocks: Vec<Vec<Form>> = std::iter::once(first)
        .chain(lines.map(|line| narrow(details(line, size))))
        .collect();

    let shown = |blocks: &[Vec<Form>]| {
        let mut lines: Vec<Line> = Vec::new();
        // Without a name the rest says nothing about which output this is.
        if blocks.first().is_some_and(|forms| !forms.is_empty()) {
            for line in blocks.iter().filter_map(|forms| forms.first()).flatten() {
                // Mirrored outputs of different modes can come down to the same size.
                // Two names broken into words may share one, which is written for each.
                if line.name || !lines.contains(line) {
                    lines.push(line.clone());
                }
            }
        }
        lines
    };
    loop {
        let lines = shown(&blocks);
        // The room is less than nothing in a box lower than its padding.
        if lines.is_empty() || self::height(&lines) <= room {
            return lines;
        }
        // Too high. First a lower form of a line, from the last line up; where there is
        // none, the last line goes.
        let lower = blocks.iter().enumerate().rev().find_map(|(i, forms)| {
            let now = self::height(forms.first()?);
            let next = forms.iter().position(|form| self::height(form) < now)?;
            Some((i, next))
        });
        match lower {
            Some((i, next)) => {
                blocks[i].drain(..next);
            }
            None => {
                if let Some(forms) = blocks.iter_mut().rev().find(|forms| !forms.is_empty()) {
                    forms.clear();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;

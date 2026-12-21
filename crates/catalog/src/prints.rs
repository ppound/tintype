//! Prints the user made of their photos, so they can see what they printed
//! before and avoid printing the same thing twice by mistake.

use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::{Catalog, Result, unix_now};

/// How a photo was printed, as the user logged it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrintDetails {
    /// Paper size, e.g. "A4" or "13×19 in".
    #[serde(default)]
    pub size: Option<String>,
    /// Paper type, e.g. "Hahnemühle Photo Rag".
    #[serde(default)]
    pub paper: Option<String>,
    #[serde(default)]
    pub black_and_white: bool,
    #[serde(default = "one")]
    pub copies: u32,
    #[serde(default)]
    pub note: Option<String>,
}

fn one() -> u32 {
    1
}

impl PrintDetails {
    /// "A4, Photo Rag, black and white, 2 copies": what was filled in.
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = [&self.size, &self.paper].into_iter().flatten().cloned().collect();
        parts.push(if self.black_and_white { "black and white" } else { "colour" }.into());
        if self.copies > 1 {
            parts.push(format!("{} copies", self.copies));
        }
        parts.join(", ")
    }
}

/// One logged print.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Print {
    pub id: i64,
    pub photo_id: i64,
    /// The file that was printed (one of a stack may have been).
    pub path: String,
    /// Unix seconds.
    pub printed_at: i64,
    #[serde(flatten)]
    pub details: PrintDetails,
}

const SELECT_PRINT: &str = "SELECT p.id, p.photo_id, ph.path, p.printed_at, p.size, p.paper, p.black_and_white,
                                   p.copies, p.note
                            FROM prints p JOIN photos ph ON ph.id = p.photo_id";

fn read_print(r: &Row) -> rusqlite::Result<Print> {
    Ok(Print {
        id: r.get(0)?,
        photo_id: r.get(1)?,
        path: r.get(2)?,
        printed_at: r.get(3)?,
        details: PrintDetails {
            size: r.get(4)?,
            paper: r.get(5)?,
            black_and_white: r.get(6)?,
            copies: r.get(7)?,
            note: r.get(8)?,
        },
    })
}

/// Trimmed, or `None` when empty.
fn clean(s: &Option<String>) -> Option<String> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

impl Catalog {
    /// Logs a print of `photo` made now; returns its id.
    pub fn log_print(&self, photo: i64, details: &PrintDetails) -> Result<i64> {
        self.log_print_at(photo, details, unix_now())
    }

    pub(crate) fn log_print_at(&self, photo: i64, details: &PrintDetails, at: i64) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO prints (photo_id, printed_at, size, paper, black_and_white, copies, note)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                photo,
                at,
                clean(&details.size),
                clean(&details.paper),
                details.black_and_white,
                details.copies.max(1),
                clean(&details.note),
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Forgets a print logged by mistake; returns the photo it was of.
    pub fn delete_print(&self, print: i64) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("DELETE FROM prints WHERE id = ?1 RETURNING photo_id", [print], |r| r.get(0))
            .optional()?)
    }

    /// Prints of `photo` and of the other photos in its stack (its RAW, JPEG
    /// and edited versions are one shot), newest first.
    pub fn prints_of_shot(&self, photo: i64) -> Result<Vec<Print>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "{SELECT_PRINT}
             WHERE p.photo_id = ?1 OR ph.stack = (SELECT stack FROM photos WHERE id = ?1)
             ORDER BY p.printed_at DESC, p.id DESC"
        ))?;
        let prints = stmt.query_map([photo], read_print)?.collect::<rusqlite::Result<_>>()?;
        Ok(prints)
    }

    /// The most recent print of any photo, to start the next one from.
    pub fn last_print(&self) -> Result<Option<Print>> {
        let sql = format!("{SELECT_PRINT} ORDER BY p.printed_at DESC, p.id DESC LIMIT 1");
        Ok(self.conn.query_row(&sql, [], read_print).optional()?)
    }

    /// Paper sizes and paper types used before, the most recently used first.
    pub fn print_choices(&self) -> Result<(Vec<String>, Vec<String>)> {
        let list = |column: &str| -> Result<Vec<String>> {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT {column} FROM prints WHERE {column} IS NOT NULL
                 GROUP BY {column} ORDER BY MAX(printed_at) DESC, MAX(id) DESC"
            ))?;
            let values = stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            Ok(values)
        };
        Ok((list("size")?, list("paper")?))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::{NewPhoto, StackPlace};

    fn photo(path: &str) -> NewPhoto {
        NewPhoto {
            path: path.into(),
            size: 1,
            mtime_ns: 1,
            hash: None,
            meta: Default::default(),
            meta_version: 1,
            error: None,
        }
    }

    fn details(size: &str, paper: &str, black_and_white: bool) -> PrintDetails {
        PrintDetails { size: Some(size.into()), paper: Some(paper.into()), black_and_white, copies: 1, note: None }
    }

    #[test]
    fn prints_of_a_shot_cover_its_stack() {
        let mut cat = Catalog::open_in_memory().unwrap();
        let ids = cat.upsert_many(&[photo("/a.raf"), photo("/a.jpg"), photo("/b.jpg")]).unwrap();
        let places: HashMap<i64, StackPlace> =
            [(ids[0], StackPlace { stack: ids[0], cover: false }), (ids[1], StackPlace { stack: ids[0], cover: true })]
                .into();
        cat.set_stacks(&places, None).unwrap();

        cat.log_print_at(ids[0], &details("A4", "Photo Rag", false), 100).unwrap();
        let again = cat.log_print_at(ids[1], &details(" A3+ ", "Baryta", true), 200).unwrap();
        cat.log_print_at(ids[2], &details("A4", "Photo Rag", false), 300).unwrap();

        let shot = cat.prints_of_shot(ids[0]).unwrap();
        assert_eq!(shot.iter().map(|p| p.printed_at).collect::<Vec<_>>(), [200, 100], "newest first, not b.jpg");
        assert_eq!(shot[0].path, "/a.jpg");
        assert_eq!(shot[0].details.size.as_deref(), Some("A3+"), "trimmed");
        assert_eq!(shot[0].details.summary(), "A3+, Baryta, black and white");
        assert!(shot[0].details.black_and_white);
        assert_eq!(cat.prints_of_shot(ids[1]).unwrap(), shot, "same from any photo of the stack");
        assert_eq!(cat.get(ids[0]).unwrap().unwrap().prints, 1);

        assert_eq!(cat.last_print().unwrap().unwrap().photo_id, ids[2]);
        let (sizes, papers) = cat.print_choices().unwrap();
        assert_eq!(sizes, ["A4", "A3+"]);
        assert_eq!(papers, ["Photo Rag", "Baryta"]);

        assert_eq!(cat.delete_print(again).unwrap(), Some(ids[1]));
        assert_eq!(cat.delete_print(again).unwrap(), None);
        assert_eq!(cat.prints_of_shot(ids[1]).unwrap().len(), 1);
    }

    #[test]
    fn unstacked_photo_and_empty_fields() {
        let mut cat = Catalog::open_in_memory().unwrap();
        let ids = cat.upsert_many(&[photo("/a.jpg"), photo("/b.jpg")]).unwrap();
        let blank = PrintDetails { size: Some("  ".into()), copies: 0, ..PrintDetails::default() };
        cat.log_print(ids[0], &blank).unwrap();
        let prints = cat.prints_of_shot(ids[0]).unwrap();
        assert_eq!(prints.len(), 1);
        assert_eq!(prints[0].details.size, None);
        assert_eq!(prints[0].details.copies, 1);
        assert!(cat.prints_of_shot(ids[1]).unwrap().is_empty(), "no stack: only its own prints");
        assert_eq!(cat.print_choices().unwrap(), (vec![], vec![]));
    }
}

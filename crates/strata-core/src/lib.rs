//! StrataPDF core: document access and tile rendering on top of MuPDF.

pub mod annot;
pub mod appearance;
pub mod doc;
pub mod fonts;
pub mod geom;
pub mod glyphs;
pub mod recode;
pub mod images;
pub mod layout;
pub mod ocr;
pub mod ocrq;
pub mod pdfcontent;
pub mod reflow;
pub mod render;
pub mod rich;
pub mod table;
pub mod text;
pub mod textlayer;

pub use doc::{AnnotOp, AnnotResult, ImageBytes, SaveOptions, DocClient, DocId, DocInfo, Document, LinkInfo, LinkTarget, OpenError, OutlineItem, Pending, SearchEvent, Waker};
pub use geom::{QuadF, RectF, SizeF};
pub use render::{RenderPool, RenderedTile, TileKey, ViewId};
pub use text::{CharPos, PageText};

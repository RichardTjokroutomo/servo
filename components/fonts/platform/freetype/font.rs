/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fs::File;
use std::sync::Arc;

use app_units::Au;
use euclid::default::{Point2D, Rect, Size2D};
use fonts_traits::{FontDataAndIndex, FontIdentifier, LocalFontIdentifier, SkrifaFont};
use log::debug;
use memmap2::Mmap;
use parking_lot::ReentrantMutex;
use read_fonts::types::GlyphId as SkrifaGlyphId;
use read_fonts::types::Tag;
use skrifa::font::{Blob, Variation};
use style::Zero;
use webrender_api::{FontInstanceFlags, FontInstancePlatformOptions};

use super::library_handle::FreeTypeLibraryHandle;
use crate::FontData;
use crate::font::{FontMetrics, FontTableMethods, FractionalPixel, PlatformFontMethods};
use crate::glyph::GlyphId;
use crate::platform::freetype::freetype_face::{
    FALLBACK_HINTING_STYLE, FontBackingStore, FreeTypeFace,
};

#[derive(Debug)]
pub struct FontTable {
    data: FontDataAndIndex,
    tag: Tag,
}

impl FontTableMethods for FontTable {
    fn buffer(&self) -> &[u8] {
        let font_ref = self.data.font_ref().expect("Font checked before creating");
        let table_data = font_ref
            .table_data(self.tag)
            .expect("Table existence checked before creating");
        table_data.as_bytes()
    }
}

pub struct PlatformFont {
    /// FreeType face. No longer read for glyph or metric queries; kept (and
    /// still sized and given variations) until the FreeType face is fully
    /// removed.
    face: ReentrantMutex<FreeTypeFace>,
    requested_face_size: Au,
    synthetic_bold: bool,
    /// Skrifa font instance at the current variation location, used for all
    /// glyph and metric queries. Rebuilt (sharing all tables) by
    /// `copy_with_variations`.
    skrifa_font: Arc<SkrifaFont>,
    /// Raw data and index, used for `table_for_tag` (raw table bytes).
    data_and_index: FontDataAndIndex,
}

impl PlatformFontMethods for PlatformFont {
    fn new_from_data(
        _font_identifier: FontIdentifier,
        font_data: &FontData,
        requested_size: Option<Au>,
    ) -> Result<PlatformFont, &'static str> {
        let library = FreeTypeLibraryHandle::get().lock();
        let data = FontBackingStore::Web(font_data.clone());
        let face = FreeTypeFace::new_from_memory(&library, data, 0)?;

        let data_and_index = FontDataAndIndex {
            data: font_data.clone(),
            index: 0,
        };
        let skrifa_font = SkrifaFont::new(
            Blob::Shared(Arc::new(font_data.clone())),
            data_and_index.index,
        )
        .ok_or("Could not create Skrifa font")?;

        let requested_face_size = match requested_size {
            Some(requested_size) => {
                // The returned (actual) size is only used for bitmap fonts and
                // is discarded here; metrics are uniformly scaled to the
                // requested size instead.
                face.set_size(requested_size)?;
                requested_size
            },
            None => Au::zero(),
        };

        Ok(PlatformFont {
            face: ReentrantMutex::new(face),
            requested_face_size,
            synthetic_bold: false,
            skrifa_font,
            data_and_index,
        })
    }

    fn new_from_local_font_identifier(
        font_identifier: LocalFontIdentifier,
        requested_size: Option<Au>,
    ) -> Result<PlatformFont, &'static str> {
        let library = FreeTypeLibraryHandle::get().lock();

        let Ok(memory_mapped_font_data) = File::open(&*font_identifier.path)
            .and_then(|file| unsafe { Mmap::map(&file) })
            .map(Arc::new)
        else {
            return Err("Could not memory map font");
        };

        let face_index = font_identifier.face_index_for_freetype();
        let face = FreeTypeFace::new_from_memory(
            &library,
            FontBackingStore::Local(memory_mapped_font_data.clone()),
            face_index,
        )?;

        let data_and_index = FontDataAndIndex {
            data: FontData::MemoryMapped(memory_mapped_font_data),
            index: font_identifier.index(),
        };
        let skrifa_font = SkrifaFont::new(
            Blob::Shared(Arc::new(data_and_index.data.clone())),
            data_and_index.index,
        )
        .ok_or("Could not create Skrifa font")?;

        let requested_face_size = match requested_size {
            Some(requested_size) => {
                // The returned (actual) size is only used for bitmap fonts and
                // is discarded here; metrics are uniformly scaled to the
                // requested size instead.
                face.set_size(requested_size)?;
                requested_size
            },
            None => Au::zero(),
        };

        Ok(PlatformFont {
            face: ReentrantMutex::new(face),
            requested_face_size,
            synthetic_bold: false,
            skrifa_font,
            data_and_index,
        })
    }

    fn create_skrifa_font(&self) -> Option<Arc<SkrifaFont>> {
        // Sharing this instance means the `SkrifaFontCache` in `Font::new` and
        // this handle agree on a single source of truth.
        Some(self.skrifa_font.clone())
    }

    fn copy_with_variations(mut self, variations: &[Variation]) -> Result<Self, &'static str> {
        // Still applied to the FreeType face while it exists (its state is no
        // longer read by the methods below).
        let library = FreeTypeLibraryHandle::get().lock();
        self.face
            .lock()
            .set_variations_for_font(variations, &library)?;
        // Rebuild the skrifa instance at the new location. This shares all
        // tables with the default instance (cheap).
        self.skrifa_font = Arc::new(
            self.skrifa_font
                .instance_builder()
                .variations(variations.iter().copied())
                .build()
                .into(),
        );
        Ok(self)
    }

    fn copy_with_synthetic_bold(mut self) -> Result<Self, &'static str> {
        self.synthetic_bold = true;
        Ok(self)
    }

    fn glyph_index(&self, codepoint: char) -> Option<GlyphId> {
        let glyph = self.skrifa_font.charmap().map_unicode(codepoint);
        if glyph.is_none() {
            debug!(
                "Invalid codepoint: U+{:04X} ('{}')",
                codepoint as u32, codepoint
            );
        }
        glyph.map(|glyph| glyph.to_u32())
    }

    fn glyph_h_advance(&self, glyph: GlyphId) -> Option<FractionalPixel> {
        let ppem = self.requested_face_size.to_f64_px();
        let uppem = self.skrifa_font.metrics().units_per_em as f64;

        let advance = self.skrifa_font.glyph_metrics().h_advance_exact(SkrifaGlyphId::new(glyph)).to_f64();
        

        Some(advance * ppem / uppem)
    }

    fn metrics(&self) -> FontMetrics {
        let ppem = self.requested_face_size.to_f64_px() as f32;
        let scaled = self.skrifa_font.metrics().scaled_f32(ppem);
        let style = self.skrifa_font.style_metrics().scaled_f32(ppem);

        // `h_line()` matches FreeType's `ascender`/`descender`/`height`
        // selection strategy: OS/2 typo metrics when `USE_TYPO_METRICS` is
        // set, otherwise `hhea`, with fallbacks for zero values.
        let line = scaled.h_line().unwrap_or_default();
        let ascent = line.ascender as f64;
        let descent = -line.descender as f64;
        let leading = line.line_gap as f64;
        let line_height = ascent + descent + leading;

        let em_height = ppem as f64;
        let max_advance = scaled.max_h_advance().unwrap_or_default() as f64;

        let underline = style.underline().unwrap_or_default();
        let underline_size = underline.thickness as f64;
        let underline_offset = underline.position as f64 + 0.5;

        // The default values for strikeout size and offset. Use OpenType spec's suggested
        // position for Roman font as the default for offset.
        let mut strikeout_size = underline_size;
        let mut strikeout_offset = em_height * 409.0 / 2048.0 + 0.5 * strikeout_size;
        if let Some(strikeout) = style
            .strike_through()
            .filter(|strikeout| strikeout.position != 0.0 && strikeout.thickness != 0.0)
        {
            strikeout_size = strikeout.thickness as f64;
            strikeout_offset = strikeout.position as f64;
        }

        // CSS 2.1, section 4.3.2 Lengths: "In the cases where it is
        // impossible or impractical to determine the x-height, a value of
        // 0.5em should be used."
        let x_height = scaled
            .x_height()
            .filter(|x_height| *x_height != 0.0)
            .map(|x_height| x_height as f64)
            .unwrap_or(0.5 * em_height);

        let mut average_advance = scaled
            .average_char_width()
            .filter(|average_advance| *average_advance != 0.0)
            .map(|average_advance| average_advance as f64)
            .unwrap_or(0.0);
        if average_advance == 0.0 {
            average_advance = self
                .glyph_index('0')
                .and_then(|idx| self.glyph_h_advance(idx))
                .unwrap_or(max_advance);
        }

        let zero_advance = self
            .glyph_index('0')
            .and_then(|idx| self.glyph_h_advance(idx))
            .map(Au::from_f64_px);
        let ic_advance = self
            .glyph_index('\u{6C34}')
            .and_then(|idx| self.glyph_h_advance(idx))
            .map(Au::from_f64_px);
        let space_advance = self
            .glyph_index(' ')
            .and_then(|idx| self.glyph_h_advance(idx))
            .unwrap_or(average_advance);

        #[cfg(debug_assertions)]
        eprintln!(
            "DIAG metrics: ppem={} x_height_raw={:?} x_height={:?} au={:?} zero_advance={:?}",
            ppem,
            scaled.x_height(),
            x_height,
            Au::from_f64_px(x_height),
            zero_advance,
        );

        FontMetrics {
            underline_size: Au::from_f64_px(underline_size),
            underline_offset: Au::from_f64_px(underline_offset),
            strikeout_size: Au::from_f64_px(strikeout_size),
            strikeout_offset: Au::from_f64_px(strikeout_offset),
            leading: Au::from_f64_px(leading),
            x_height: Au::from_f64_px(x_height),
            em_size: Au::from_f64_px(em_height),
            ascent: Au::from_f64_px(ascent),
            descent: Au::from_f64_px(descent),
            max_advance: Au::from_f64_px(max_advance),
            average_advance: Au::from_f64_px(average_advance),
            line_height: Au::from_f64_px(line_height),
            zero_advance,
            ic_advance,
            space_advance: Au::from_f64_px(space_advance),
        }
    }

    fn table_for_tag(&self, tag: Tag) -> Option<FontTable> {
        let font_ref = self.data_and_index.font_ref().ok()?;
        let _table_data = font_ref.table_data(tag)?;
        Some(FontTable {
            data: self.data_and_index.clone(),
            tag,
        })
    }

    fn typographic_bounds(&self, glyph_id: GlyphId) -> Rect<f32> {
        let ppem = self.requested_face_size.to_f64_px() as f32;
        let Some(extents) = self
            .skrifa_font
            .glyph_metrics()
            .scaled_f32(ppem)
            .extents(SkrifaGlyphId::new(glyph_id))
        else {
            debug!("Unable to load glyph {}.", glyph_id);
            return Rect::default();
        };

        Rect::new(
            Point2D::new(extents.x_bearing, extents.y_bearing - extents.height),
            Size2D::new(extents.width, extents.height),
        )
    }

    fn webrender_font_instance_flags(&self) -> FontInstanceFlags {
        // On other platforms, we only pass this when we know that we are loading a font with
        // color characters, but not passing this flag simply *prevents* WebRender from
        // loading bitmaps. There's no harm to always passing it.
        let mut flags = FontInstanceFlags::EMBEDDED_BITMAPS;

        // TODO: Add support for synthetic italics.
        // <https://github.com/servo/servo/issues/39637>
        if self.synthetic_bold {
            flags |= FontInstanceFlags::SYNTHETIC_BOLD;
        }

        flags
    }

    fn webrender_font_instance_platform_options(&self) -> FontInstancePlatformOptions {
        FontInstancePlatformOptions {
            // TODO: We should eventually read the hinting style from the system when
            // possible such as from Fontconfig.
            hinting: FALLBACK_HINTING_STYLE,
            ..Default::default()
        }
    }
}

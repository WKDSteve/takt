// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Pixelformate und Farbraum-Beschreibung.
//!
//! Diese Typen sind bewusst getrennt von den Frame-Daten: ein Frame kann in
//! jedem Format vorliegen, aber die Farbraum-Interpretation entscheidet, was
//! der Shader daraus macht. Der haeufigste Fehler in Video-Pipelines ist ein
//! Frame, dessen Farbmetadaten unterwegs verloren gehen — dann sieht HDR
//! aus wie flaues SDR, und niemand weiss, wo es passiert ist.

/// Speicheranordnung der Bilddaten.
///
/// Hardware-Decoder liefern fast immer `Nv12` oder `P010`; alles andere ist
/// Software-Pfad oder Zwischenergebnis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PixelFormat {
    /// 8 Bit, Luma-Ebene plus verschachtelte Chroma-Ebene, 4:2:0.
    /// Das Standardformat aller Hardware-Decoder.
    Nv12,
    /// 10 Bit in 16-Bit-Woertern, sonst wie [`PixelFormat::Nv12`].
    /// Der HDR-Pfad.
    P010,
    /// Drei getrennte Ebenen, 8 Bit, 4:2:0. Der Software-Klassiker.
    Yuv420P,
    /// Drei getrennte Ebenen, 10 Bit.
    Yuv420P10,
    /// Drei getrennte Ebenen, 12 Bit in den unteren Bits von 16-Bit-Woertern, 4:2:0.
    Yuv420P12,
    /// Drei getrennte Ebenen, 8 Bit, 4:2:2: Chroma halb so breit, aber so hoch
    /// wie Luma. Kameras und Schnittmaterial.
    Yuv422P,
    /// Wie [`PixelFormat::Yuv422P`], 10 Bit in den unteren Bits von 16-Bit-Woertern.
    Yuv422P10,
    /// Wie [`PixelFormat::Yuv422P`], 12 Bit in den unteren Bits von 16-Bit-Woertern.
    Yuv422P12,
    /// Drei getrennte Ebenen ohne Chroma-Unterabtastung.
    Yuv444P,
    /// Wie [`PixelFormat::Yuv444P`], 10 Bit in den unteren Bits von 16-Bit-Woertern.
    Yuv444P10,
    /// Wie [`PixelFormat::Yuv444P`], 12 Bit in den unteren Bits von 16-Bit-Woertern.
    Yuv444P12,
    /// 8 Bit pro Kanal, RGBA verschachtelt. Ziel der Compositing-Stufe.
    Rgba8,
    /// 8 Bit pro Kanal, vier Bytes je Pixel in der Reihenfolge R, G, B, X.
    ///
    /// Das vierte Byte ist Fuellung und **kein Alpha**: sein Inhalt ist
    /// unbestimmt, wer das Bild zeichnet, behandelt es als deckend. Das ist
    /// `rgb0` von FFmpeg und mpv, das Format, in dem ein Software-Renderer
    /// ein fertig gewandeltes Bild (samt eingezeichneter Untertitel) abgibt.
    /// Vier Bytes statt drei, weil Zeilen und Pixel dann auf Wortgrenzen
    /// liegen und eine GPU-Textur (`Rgba8`) sie ohne Umpacken annimmt.
    Rgb0,
    /// 16 Bit Gleitkomma pro Kanal. Zwischenformat fuer HDR-Compositing.
    Rgba16F,
}

impl PixelFormat {
    /// Anzahl getrennter Speicherebenen.
    #[must_use]
    pub const fn planes(self) -> usize {
        match self {
            Self::Nv12 | Self::P010 => 2,
            Self::Yuv420P
            | Self::Yuv420P10
            | Self::Yuv420P12
            | Self::Yuv422P
            | Self::Yuv422P10
            | Self::Yuv422P12
            | Self::Yuv444P
            | Self::Yuv444P10
            | Self::Yuv444P12 => 3,
            Self::Rgba8 | Self::Rgb0 | Self::Rgba16F => 1,
        }
    }

    /// Bits pro Komponente.
    #[must_use]
    pub const fn bit_depth(self) -> u8 {
        match self {
            Self::Nv12
            | Self::Yuv420P
            | Self::Yuv422P
            | Self::Yuv444P
            | Self::Rgba8
            | Self::Rgb0 => 8,
            Self::P010 | Self::Yuv420P10 | Self::Yuv422P10 | Self::Yuv444P10 => 10,
            Self::Yuv420P12 | Self::Yuv422P12 | Self::Yuv444P12 => 12,
            Self::Rgba16F => 16,
        }
    }

    /// Ob das Format Chroma horizontal und vertikal halbiert (4:2:0).
    #[must_use]
    pub const fn is_subsampled_420(self) -> bool {
        matches!(self.chroma_divisors(), (2, 2))
    }

    /// Durch wie viel Breite und Hoehe der Chroma-Ebenen geteilt sind:
    /// `(2, 2)` bei 4:2:0, `(2, 1)` bei 4:2:2, sonst `(1, 1)`.
    #[must_use]
    pub const fn chroma_divisors(self) -> (u32, u32) {
        match self {
            Self::Nv12 | Self::P010 | Self::Yuv420P | Self::Yuv420P10 | Self::Yuv420P12 => (2, 2),
            Self::Yuv422P | Self::Yuv422P10 | Self::Yuv422P12 => (2, 1),
            Self::Yuv444P
            | Self::Yuv444P10
            | Self::Yuv444P12
            | Self::Rgba8
            | Self::Rgb0
            | Self::Rgba16F => (1, 1),
        }
    }

    /// Ob das Format bereits im RGB-Raum liegt.
    #[must_use]
    pub const fn is_rgb(self) -> bool {
        matches!(self, Self::Rgba8 | Self::Rgb0 | Self::Rgba16F)
    }

    /// Ob das Format einen Alphakanal traegt.
    ///
    /// [`PixelFormat::Rgb0`] hat vier Bytes je Pixel, aber keinen: sein
    /// viertes Byte darf nie als Deckkraft gelesen werden.
    #[must_use]
    pub const fn has_alpha(self) -> bool {
        matches!(self, Self::Rgba8 | Self::Rgba16F)
    }

    /// Komponenten je Pixel in der Ebene `plane`, Fuellbytes mitgezaehlt;
    /// 0 fuer eine Ebene, die das Format nicht hat.
    ///
    /// Zusammen mit [`PixelFormat::bit_depth`] ergibt das die Bytes je Pixel
    /// einer Zeile: 4 bei [`PixelFormat::Rgba8`] und [`PixelFormat::Rgb0`],
    /// 2 in der Chroma-Ebene von [`PixelFormat::Nv12`].
    #[must_use]
    pub const fn components(self, plane: usize) -> usize {
        match (self, plane) {
            // Verschachteltes Chroma haelt U und V nebeneinander.
            (Self::Nv12 | Self::P010, 1) => 2,
            (Self::Rgba8 | Self::Rgb0 | Self::Rgba16F, 0) => 4,
            (_, p) if p < self.planes() => 1,
            _ => 0,
        }
    }
}

/// Farbprimaerwerte, also der Umfang des darstellbaren Farbraums.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ColorPrimaries {
    /// BT.709 — HD-Video, sRGB-Primaerwerte. Der Alltagsfall.
    #[default]
    Bt709,
    /// BT.601 mit 525 Zeilen (NTSC), die Primaerwerte von SMPTE 170M.
    Bt601Ntsc,
    /// BT.601 mit 625 Zeilen (PAL, SECAM), die Primaerwerte von BT.470 BG.
    /// Nicht dieselben wie bei 525 Zeilen: wer beide gleich behandelt,
    /// verschiebt Rot und Gruen sichtbar.
    Bt601Pal,
    /// BT.2020 — UHD und HDR, deutlich weiterer Farbraum.
    Bt2020,
    /// DCI-P3 — Kino, Weisspunkt des Projektors (kein D65).
    DciP3,
    /// Display P3 — die Primaerwerte von DCI-P3 mit Weisspunkt D65
    /// (Apple-Displays, viele Telefone).
    DisplayP3,
    /// Aus der Datei nicht ermittelbar.
    Unknown,
}

/// Uebertragungsfunktion, umgangssprachlich Gamma.
///
/// Der entscheidende Unterschied zwischen SDR und HDR liegt hier, nicht bei
/// den Primaerwerten: PQ und HLG kodieren absolute beziehungsweise relative
/// Leuchtdichte statt eines Gamma-Verlaufs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TransferFunction {
    /// BT.709-Gamma. Der SDR-Standardfall.
    #[default]
    Bt709,
    /// sRGB-Gamma. Aehnlich BT.709, aber nicht identisch.
    Srgb,
    /// Perceptual Quantizer, SMPTE ST 2084 — HDR10, Dolby Vision.
    Pq,
    /// Hybrid Log-Gamma, ARIB STD-B67 — Rundfunk-HDR, SDR-abwaertskompatibel.
    Hlg,
    /// Linear. Nur als Zwischenzustand im Compositing.
    Linear,
    /// Aus der Datei nicht ermittelbar.
    Unknown,
}

impl TransferFunction {
    /// Ob diese Funktion einen HDR-Signalpfad beschreibt.
    #[must_use]
    pub const fn is_hdr(self) -> bool {
        matches!(self, Self::Pq | Self::Hlg)
    }
}

/// Wie die Werte eines Bildes als Farbe zu lesen sind: Primaerwerte,
/// Uebertragungsfunktion und Wertebereich zusammen.
///
/// Dieselbe Angabe beschreibt zwei verschiedene Dinge, die nicht gleich sein
/// muessen: was eine Quelle ueber ihr Bild sagt, und was in einem Frame
/// tatsaechlich steht ([`crate::FrameMeta::color`]). Ein Backend, das das
/// Bild selbst umrechnet, liefert Frames in einem anderen Farbraum als die
/// Datei nennt.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ColorDescription {
    /// Farbprimaerwerte.
    pub primaries: ColorPrimaries,
    /// Uebertragungsfunktion.
    pub transfer: TransferFunction,
    /// Wertebereich der Komponenten.
    pub range: ColorRange,
}

impl ColorDescription {
    /// Ob die Angabe einen HDR-Signalpfad beschreibt.
    #[must_use]
    pub const fn is_hdr(&self) -> bool {
        self.transfer.is_hdr()
    }
}

/// Die Koeffizienten, mit denen Y'CbCr zu R'G'B' wird (H.273
/// `MatrixCoefficients`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MatrixCoefficients {
    /// BT.709: Kr 0,2126, Kb 0,0722.
    Bt709,
    /// BT.601, beide Zeilensysteme: Kr 0,299, Kb 0,114.
    Bt601,
    /// BT.2020 mit nicht konstanter Leuchtdichte: Kr 0,2627, Kb 0,0593.
    Bt2020Ncl,
}

impl MatrixCoefficients {
    /// Die Matrix, die eine Datei mit diesen Primaerwerten fast immer nutzt:
    /// der Rueckfall fuer eine Quelle, die ihre Matrix nicht nennt.
    #[must_use]
    pub const fn for_primaries(primaries: ColorPrimaries) -> Self {
        match primaries {
            ColorPrimaries::Bt601Ntsc | ColorPrimaries::Bt601Pal => Self::Bt601,
            ColorPrimaries::Bt2020 => Self::Bt2020Ncl,
            _ => Self::Bt709,
        }
    }

    /// Die Matrix zu einem Codepunkt aus H.273, `None` fuer "nicht
    /// angegeben" (2) und fuer jede, die Takt nicht rechnet.
    #[must_use]
    pub const fn from_code_point(code: u32) -> Option<Self> {
        match code {
            1 => Some(Self::Bt709),
            5 | 6 => Some(Self::Bt601),
            9 => Some(Self::Bt2020Ncl),
            _ => None,
        }
    }
}

/// Wo die Chroma-Werte eines 4:2:0-Bildes zwischen den Luma-Pixeln liegen
/// (H.273 `ChromaLocType`).
///
/// Wer die Lage uebergeht, verschiebt die Farbe um einen halben Luma-Pixel
/// gegen die Helligkeit: ein farbiger Saum an senkrechten Kanten.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChromaLocation {
    /// Auf der linken Luma-Spalte, senkrecht zwischen zwei Zeilen: MPEG-2,
    /// H.264, HEVC. Gilt auch, wo die Datei nichts sagt.
    #[default]
    Left,
    /// In der Mitte der vier Luma-Pixel: JPEG, MPEG-1.
    Center,
    /// Auf dem linken oberen Luma-Pixel: UHD und HDR nach BT.2020.
    TopLeft,
    /// Waagerecht zwischen zwei Spalten, auf der oberen Zeile.
    Top,
    /// Auf dem linken unteren Luma-Pixel.
    BottomLeft,
    /// Waagerecht zwischen zwei Spalten, auf der unteren Zeile.
    Bottom,
}

/// Was ein HDR-Strom ueber seine Helligkeit sagt: das Display, auf dem er
/// gemastert wurde (SMPTE ST 2086), und sein hellster Inhalt (CTA-861.3).
///
/// Ganze Zahlen in den Einheiten der Normen, damit der Vergleich zweier
/// Bilder exakt bleibt. 0 heisst ueberall "nicht angegeben".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct HdrMetadata {
    /// Groesste Leuchtdichte des Mastering-Displays in 0,0001 cd/m².
    pub mastering_max: u32,
    /// Kleinste Leuchtdichte des Mastering-Displays in 0,0001 cd/m².
    pub mastering_min: u32,
    /// `MaxCLL`: der hellste Pixel des Stroms in cd/m².
    pub max_cll: u32,
    /// `MaxFALL`: das hellste Bildmittel des Stroms in cd/m².
    pub max_fall: u32,
}

impl HdrMetadata {
    /// Leuchtdichte, die ein PQ-Signal von 1 meint, in cd/m²: heller kann
    /// kein Strom sein.
    pub const PEAK_LIMIT: u32 = 10_000;
    /// Dieselbe Grenze in den Einheiten von
    /// [`HdrMetadata::mastering_max`].
    pub const MASTERING_LIMIT: u32 = Self::PEAK_LIMIT * 10_000;

    /// Wie hell der Strom hoechstens wird, in cd/m²: die Spitze des
    /// Mastering-Displays, ohne diese Angabe sein hellster Pixel. `None`,
    /// wenn er keines von beiden nennt.
    ///
    /// Die Spitze des Displays geht vor, obwohl `MaxCLL` naeher am Bild
    /// waere: der Wert fehlt oft oder stimmt nicht, und ein zu kleiner
    /// schneidet Lichter ab. libplacebo (mpv) haelt es ebenso.
    ///
    /// Nie mehr als [`HdrMetadata::PEAK_LIMIT`]. Bruchteile eines cd/m²
    /// fallen weg; eine Spitze unter 1 cd/m² ist keine Angabe.
    #[must_use]
    pub const fn peak_nits(&self) -> Option<u32> {
        let mastering = self.mastering_max / 10_000;
        let peak = if mastering > 0 {
            mastering
        } else {
            self.max_cll
        };
        match peak {
            0 => None,
            Self::PEAK_LIMIT.. => Some(Self::PEAK_LIMIT),
            peak => Some(peak),
        }
    }
}

/// Was ein Strom ueber sein Bild sagt und [`ColorDescription`] nicht traegt.
///
/// Der Default ist "nichts angegeben".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ColorDetail {
    /// Die Y'CbCr-Matrix; `None`, wenn der Strom keine (bekannte) nennt.
    /// Dann gilt [`MatrixCoefficients::for_primaries`].
    pub matrix: Option<MatrixCoefficients>,
    /// Lage der Chroma-Werte; ohne Bedeutung ohne Unterabtastung.
    pub chroma: ChromaLocation,
    /// Helligkeitsangaben eines HDR-Stroms.
    pub hdr: HdrMetadata,
}

/// Wertebereich der Komponenten.
///
/// Die Verwechslung dieser beiden Faelle ist der Grund fuer ausgewaschene
/// oder zu kontrastreiche Wiedergabe — ein Klassiker bei HDMI-Ausgabe.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ColorRange {
    /// Studio-Bereich: 16..235 bei 8 Bit. Der Normalfall bei Video.
    #[default]
    Limited,
    /// Voller Bereich: 0..255 bei 8 Bit. Der Normalfall bei Standbildern.
    Full,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ebenen_und_tiefe() {
        assert_eq!(PixelFormat::Nv12.planes(), 2);
        assert_eq!(PixelFormat::Yuv420P.planes(), 3);
        assert_eq!(PixelFormat::Rgba8.planes(), 1);
        assert_eq!(PixelFormat::P010.bit_depth(), 10);
        for (format, bits, chroma) in [
            (PixelFormat::Yuv420P12, 12, (2, 2)),
            (PixelFormat::Yuv422P, 8, (2, 1)),
            (PixelFormat::Yuv422P10, 10, (2, 1)),
            (PixelFormat::Yuv422P12, 12, (2, 1)),
            (PixelFormat::Yuv444P, 8, (1, 1)),
            (PixelFormat::Yuv444P10, 10, (1, 1)),
            (PixelFormat::Yuv444P12, 12, (1, 1)),
        ] {
            assert_eq!(format.planes(), 3, "{format:?}");
            assert_eq!(format.bit_depth(), bits, "{format:?}");
            assert_eq!(format.chroma_divisors(), chroma, "{format:?}");
            assert_eq!(format.is_subsampled_420(), chroma == (2, 2), "{format:?}");
            assert!(!format.is_rgb());
        }
    }

    #[test]
    fn rgb0_ist_rgb_mit_fuellbyte_statt_alpha() {
        let f = PixelFormat::Rgb0;
        assert_eq!(f.planes(), 1);
        assert_eq!(f.bit_depth(), 8);
        assert!(f.is_rgb());
        assert!(!f.is_subsampled_420());
        // Vier Bytes je Pixel wie Rgba8, aber das vierte ist keine Deckkraft.
        assert_eq!(f.components(0), 4);
        assert_eq!(f.components(0), PixelFormat::Rgba8.components(0));
        assert!(!f.has_alpha());
        assert!(PixelFormat::Rgba8.has_alpha());
        assert!(!PixelFormat::Nv12.has_alpha());
    }

    #[test]
    fn komponenten_je_ebene() {
        assert_eq!(PixelFormat::Nv12.components(0), 1);
        assert_eq!(PixelFormat::Nv12.components(1), 2);
        assert_eq!(PixelFormat::Nv12.components(2), 0, "NV12 hat zwei Ebenen");
        assert_eq!(PixelFormat::Yuv420P.components(2), 1);
        assert_eq!(PixelFormat::Rgba16F.components(0), 4);
        assert_eq!(PixelFormat::Rgb0.components(1), 0);
    }

    #[test]
    fn hdr_haengt_an_der_uebertragungsfunktion() {
        assert!(TransferFunction::Pq.is_hdr());
        assert!(TransferFunction::Hlg.is_hdr());
        assert!(!TransferFunction::Bt709.is_hdr());
    }

    #[test]
    fn die_beiden_bt601_und_die_beiden_p3_sind_verschiedene_primaerwerte() {
        assert_ne!(ColorPrimaries::Bt601Ntsc, ColorPrimaries::Bt601Pal);
        assert_ne!(ColorPrimaries::DciP3, ColorPrimaries::DisplayP3);
    }

    #[test]
    fn eine_farbangabe_ist_hdr_wie_ihre_uebertragungsfunktion() {
        let sdr = ColorDescription::default();
        assert_eq!(sdr.primaries, ColorPrimaries::Bt709);
        assert_eq!(sdr.range, ColorRange::Limited);
        assert!(!sdr.is_hdr());
        let hdr = ColorDescription {
            primaries: ColorPrimaries::Bt2020,
            transfer: TransferFunction::Pq,
            range: ColorRange::Limited,
        };
        assert!(hdr.is_hdr());
        // Weite Primaerwerte allein sind kein HDR.
        let wide = ColorDescription {
            transfer: TransferFunction::Bt709,
            ..hdr
        };
        assert!(!wide.is_hdr());
    }

    #[test]
    fn die_matrix_kommt_aus_dem_codepunkt_oder_aus_den_primaerwerten() {
        use MatrixCoefficients as M;
        let of = M::from_code_point;
        assert_eq!(
            [of(1), of(5), of(6), of(9)].map(Option::unwrap),
            [M::Bt709, M::Bt601, M::Bt601, M::Bt2020Ncl]
        );
        // RGB, nicht angegeben, konstante Leuchtdichte, ICtCp, Unsinn.
        assert!([0, 2, 10, 14, u32::MAX].iter().all(|&c| of(c).is_none()));
        assert_eq!(M::for_primaries(ColorPrimaries::Bt2020), M::Bt2020Ncl);
        assert_eq!(M::for_primaries(ColorPrimaries::Bt601Pal), M::Bt601);
        assert_eq!(M::for_primaries(ColorPrimaries::Unknown), M::Bt709);
    }

    #[test]
    fn die_spitze_ist_die_des_mastering_displays_sonst_der_hellste_pixel() {
        let nothing = HdrMetadata::default();
        assert_eq!(nothing.peak_nits(), None);
        let mastering = HdrMetadata {
            mastering_max: 40_000_000,
            mastering_min: 50,
            ..nothing
        };
        assert_eq!(mastering.peak_nits(), Some(4000));
        let content = HdrMetadata {
            max_cll: 650,
            max_fall: 120,
            ..nothing
        };
        assert_eq!(content.peak_nits(), Some(650));
        let both = HdrMetadata {
            max_cll: 650,
            ..mastering
        };
        assert_eq!(both.peak_nits(), Some(4000));
        // Mehr als PQ darstellen kann, und weniger als ein cd/m².
        let bright = HdrMetadata {
            max_cll: 65_535,
            ..nothing
        };
        assert_eq!(bright.peak_nits(), Some(10_000));
        let dark = HdrMetadata {
            mastering_max: 9_999,
            ..nothing
        };
        assert_eq!(dark.peak_nits(), None);
    }

    #[test]
    fn standardwerte_sind_der_sdr_alltagsfall() {
        assert_eq!(ColorPrimaries::default(), ColorPrimaries::Bt709);
        assert_eq!(TransferFunction::default(), TransferFunction::Bt709);
        assert_eq!(ColorRange::default(), ColorRange::Limited);
        let detail = ColorDetail::default();
        assert_eq!((detail.matrix, detail.chroma), (None, ChromaLocation::Left));
        assert_eq!(detail.hdr.peak_nits(), None);
    }
}

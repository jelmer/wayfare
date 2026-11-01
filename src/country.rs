//! Country name inference.
//!
//! What tripmate has to go on varies with the extractor: an airport
//! reservation carries an IATA code (or often just a city name), a
//! structured `PostalAddress` carries an `addressCountry` that may be
//! a name or an ISO code, and a booking.com-style address string has
//! the country as its last comma-separated part. This module distils
//! "country" out of whichever of those is present, and normalises to
//! a stable short form used for trip titles.
//!
//! Short form matters: `isocountry`'s official names ("United
//! Kingdom of Great Britain and Northern Ireland", "United States of
//! America") are correct but read poorly on a trip page, so common
//! entries get an override.

use isocountry::CountryCode;

use crate::model::Place;

/// The country a place is in, if we can work it out. Airports resolve
/// via `airport-data`; anything else has to say so in its
/// `addressCountry` or at the tail of its address.
pub fn country_of(place: &Place) -> Option<Country> {
    if let Some(code) = place.iata()
        && let Some(code) = airport_country(code)
    {
        return Country::from_alpha2(code);
    }
    if let Some(raw) = place.country.as_deref()
        && let Some(country) = country_from_text(raw)
    {
        return Some(country);
    }
    if let Some(address) = place.address.as_deref()
        && let Some(country) = country_from_address(address)
    {
        return Some(country);
    }
    None
}

/// A country in the form tripmate wants to render. Comparisons are
/// by ISO alpha-2 code so different spellings of the same country
/// (`United States of America` vs `USA`) count as one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Country {
    /// ISO 3166-1 alpha-2 code. Used for equality.
    pub alpha2: &'static str,
    /// Short display name, chosen for readability - "United States"
    /// rather than isocountry's "United States of America".
    pub display: &'static str,
    /// Whether English usually prefixes the country name with "the",
    /// as in "the US" or "the Netherlands". Used by [`with_article`].
    pub definite_article: bool,
}

impl Country {
    /// Render with a leading "the " for countries that read that way
    /// in English, else just the name.
    pub fn with_article(&self) -> String {
        match self.definite_article {
            true => format!("the {}", self.display),
            false => self.display.to_string(),
        }
    }

    pub fn from_alpha2(code: &str) -> Option<Self> {
        let iso = CountryCode::for_alpha2_caseless(code).ok()?;
        Some(Self::from_iso(iso))
    }

    fn from_iso(iso: CountryCode) -> Self {
        let alpha2 = iso.alpha2();
        // Check the friendly-name table for a shorter display; fall
        // back to isocountry's own name when nothing overrides it.
        for (code, _aliases, display, article) in FRIENDLY {
            if *code == alpha2 {
                return Self {
                    alpha2,
                    display,
                    definite_article: *article,
                };
            }
        }
        Self {
            alpha2,
            display: iso.name(),
            definite_article: false,
        }
    }
}

/// Look an airport IATA code up and return its country, if the code
/// is one we recognise.
fn airport_country(code: &str) -> Option<&'static str> {
    static DATA: std::sync::OnceLock<airport_data::AirportData> = std::sync::OnceLock::new();
    let data = DATA.get_or_init(airport_data::AirportData::new);
    let airport = data.get_airport_by_iata(&code.to_ascii_uppercase()).ok()?;
    // The lookup owns its String; leaking it as a `&'static str` for
    // Country would be wrong, so match into our own static table.
    // The set of ISO alpha-2 codes is small and fixed, and
    // isocountry re-derives them anyway - route the code through the
    // enum to get back a proper &'static str.
    let iso = CountryCode::for_alpha2_caseless(&airport.country_code).ok()?;
    Some(iso.alpha2())
}

/// Parse a country name off the tail of a booking.com-style address
/// string ("Bizetlaan 1, Zuidwest, Utrecht, 3533 KC, Netherlands").
fn country_from_address(address: &str) -> Option<Country> {
    country_from_text(address.rsplit(',').next()?)
}

/// Resolve a country from however a reservation spelled it: a short
/// common name ("UK"), isocountry's official name, or a bare ISO
/// alpha-2 or alpha-3 code in any case. The friendly overrides are
/// searched first so "United Kingdom" resolves without needing
/// "United Kingdom of Great Britain and Northern Ireland".
pub(crate) fn country_from_text(text: &str) -> Option<Country> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    for (alpha2, aliases, display, article) in FRIENDLY {
        for alias in *aliases {
            if text.eq_ignore_ascii_case(alias) {
                return Some(Country {
                    alpha2,
                    display,
                    definite_article: *article,
                });
            }
        }
    }
    for iso in ALL_COUNTRY_CODES {
        if text.eq_ignore_ascii_case(iso.name()) {
            return Some(Country::from_iso(*iso));
        }
    }
    let iso = match text.len() {
        2 => CountryCode::for_alpha2_caseless(text).ok()?,
        3 => CountryCode::for_alpha3_caseless(text).ok()?,
        _ => return None,
    };
    Some(Country::from_iso(iso))
}

/// Short names and article rules for countries whose ISO 3166-1
/// name reads poorly in a trip title. `aliases` are the spellings
/// tripmate accepts on input (address tails, config text, etc.);
/// `display` is what a trip title uses.
type FriendlyEntry = (&'static str, &'static [&'static str], &'static str, bool);

const FRIENDLY: &[FriendlyEntry] = &[
    (
        "US",
        &["United States", "United States of America", "USA", "US"],
        "US",
        true,
    ),
    (
        "GB",
        &[
            "United Kingdom",
            "United Kingdom of Great Britain and Northern Ireland",
            "UK",
            "Great Britain",
            "GB",
        ],
        "UK",
        true,
    ),
    (
        "NL",
        &["Netherlands", "The Netherlands", "NL"],
        "Netherlands",
        true,
    ),
    ("AE", &["United Arab Emirates", "UAE"], "UAE", true),
    ("PH", &["Philippines"], "Philippines", true),
    ("CZ", &["Czechia", "Czech Republic"], "Czechia", false),
    (
        "KR",
        &["Korea, Republic of", "South Korea"],
        "South Korea",
        false,
    ),
    ("RU", &["Russian Federation", "Russia"], "Russia", false),
    ("IR", &["Iran, Islamic Republic of", "Iran"], "Iran", false),
    (
        "VE",
        &["Venezuela, Bolivarian Republic of", "Venezuela"],
        "Venezuela",
        false,
    ),
    (
        "BO",
        &["Bolivia, Plurinational State of", "Bolivia"],
        "Bolivia",
        false,
    ),
    (
        "TZ",
        &["Tanzania, United Republic of", "Tanzania"],
        "Tanzania",
        false,
    ),
    ("MD", &["Moldova, Republic of", "Moldova"], "Moldova", false),
    ("SY", &["Syrian Arab Republic", "Syria"], "Syria", false),
    (
        "LA",
        &["Lao People's Democratic Republic", "Laos"],
        "Laos",
        false,
    ),
    (
        "TW",
        &["Taiwan, Province of China", "Taiwan"],
        "Taiwan",
        false,
    ),
    ("VN", &["Viet Nam", "Vietnam"], "Vietnam", false),
];

/// Look at every ISO country in turn so `country_from_address` can
/// match by isocountry's official spelling when no friendly override
/// covers it. Iterating the enum by hand is verbose; keep it here so
/// the free function stays readable.
const ALL_COUNTRY_CODES: &[CountryCode] = &{
    use isocountry::CountryCode::*;
    [
        AFG, ALA, ALB, DZA, ASM, AND, AGO, AIA, ATA, ATG, ARG, ARM, ABW, AUS, AUT, AZE, BHS, BHR,
        BGD, BRB, BLR, BEL, BLZ, BEN, BMU, BTN, BOL, BES, BIH, BWA, BVT, BRA, IOT, BRN, BGR, BFA,
        BDI, CPV, KHM, CMR, CAN, CYM, CAF, TCD, CHL, CHN, CXR, CCK, COL, COM, COG, COD, COK, CRI,
        CIV, HRV, CUB, CUW, CYP, CZE, DNK, DJI, DMA, DOM, ECU, EGY, SLV, GNQ, ERI, EST, ETH, FLK,
        FRO, FJI, FIN, FRA, GUF, PYF, ATF, GAB, GMB, GEO, DEU, GHA, GIB, GRC, GRL, GRD, GLP, GUM,
        GTM, GGY, GIN, GNB, GUY, HTI, HMD, VAT, HND, HKG, HUN, ISL, IND, IDN, IRN, IRQ, IRL, IMN,
        ISR, ITA, JAM, JPN, JEY, JOR, KAZ, KEN, KIR, PRK, KOR, KWT, KGZ, LAO, LVA, LBN, LSO, LBR,
        LBY, LIE, LTU, LUX, MAC, MKD, MDG, MWI, MYS, MDV, MLI, MLT, MHL, MTQ, MRT, MUS, MYT, MEX,
        FSM, MDA, MCO, MNG, MNE, MSR, MAR, MOZ, MMR, NAM, NRU, NPL, NLD, NCL, NZL, NIC, NER, NGA,
        NIU, NFK, MNP, NOR, OMN, PAK, PLW, PSE, PAN, PNG, PRY, PER, PHL, PCN, POL, PRT, PRI, QAT,
        REU, ROU, RUS, RWA, BLM, SHN, KNA, LCA, MAF, SPM, VCT, WSM, SMR, STP, SAU, SEN, SRB, SYC,
        SLE, SGP, SXM, SVK, SVN, SLB, SOM, ZAF, SGS, SSD, ESP, LKA, SDN, SUR, SJM, SWZ, SWE, CHE,
        SYR, TWN, TJK, TZA, THA, TLS, TGO, TKL, TON, TTO, TUN, TUR, TKM, TCA, TUV, UGA, UKR, ARE,
        GBR, USA, UMI, URY, UZB, VUT, VEN, VNM, VGB, VIR, WLF, ESH, YEM, ZMB, ZWE,
    ]
};

#[cfg(test)]
mod tests {
    use super::*;

    fn place_with_address(address: &str) -> Place {
        Place {
            address: Some(address.to_string()),
            ..Default::default()
        }
    }

    /// Booking.com tails "..., Netherlands" resolve to a friendly
    /// short name, without going through isocountry's full spelling.
    #[test]
    fn hotel_addresses_reach_the_country_by_tail() {
        let p = place_with_address("Bizetlaan 1, Utrecht, 3533 KC, Netherlands");
        let country = country_of(&p).expect("has country");
        assert_eq!(country.alpha2, "NL");
        assert_eq!(country.display, "Netherlands");
        assert!(country.definite_article, "Netherlands takes 'the'");
    }

    /// A US address, so trip titles read as "Trip to the US" rather
    /// than "Trip to the United States of America".
    #[test]
    fn us_addresses_normalise_to_the_short_form() {
        let p = place_with_address("1 Amphitheatre Pkwy, Mountain View, CA 94043, USA");
        let country = country_of(&p).expect("has country");
        assert_eq!(country.alpha2, "US");
        assert_eq!(country.with_article(), "the US");
    }

    /// A UK address reads as "the UK" no matter which of the
    /// several ways the address spelled it.
    #[test]
    fn uk_addresses_resolve_through_the_friendly_aliases() {
        for spelling in [
            "10 Downing Street, London, SW1A 2AA, United Kingdom",
            "Buckingham Palace, London, SW1A 1AA, UK",
        ] {
            let p = place_with_address(spelling);
            assert_eq!(
                country_of(&p).unwrap().with_article(),
                "the UK",
                "{spelling}"
            );
        }
    }

    /// A country not on the friendly list still resolves through
    /// isocountry, without the definite article.
    #[test]
    fn other_countries_use_the_iso_name() {
        let p = place_with_address("Fornebuveien 80, 1325 Fornebu, Norway");
        let country = country_of(&p).expect("has country");
        assert_eq!(country.alpha2, "NO");
        assert_eq!(country.display, "Norway");
        assert!(!country.definite_article);
    }

    /// booking.com writes the country as a bare ISO code in whatever
    /// case the hotel typed it; every such spelling should resolve.
    #[test]
    fn bare_iso_codes_resolve_whatever_the_case() {
        for (spelling, alpha2) in [
            ("Nyhavn 1, 1051 Copenhagen, dk", "DK"),
            ("Rua Augusta 1, 1100-053 Lisboa, PT", "PT"),
            ("Rue Neuve 1, 1000 Bruxelles, be", "BE"),
            ("Drottninggatan 1, 111 51 Stockholm, SE", "SE"),
            ("Shibuya 1-1, Tokyo, JPN", "JP"),
        ] {
            let p = place_with_address(spelling);
            assert_eq!(country_of(&p).map(|c| c.alpha2), Some(alpha2), "{spelling}");
        }
    }

    /// A reservation that spells the country out in `addressCountry`
    /// resolves from that field alone, without an address line.
    #[test]
    fn the_country_field_resolves_on_its_own() {
        for (raw, alpha2) in [("Chile", "CL"), ("HR", "HR"), ("United Kingdom", "GB")] {
            let p = Place {
                name: Some("Somewhere".to_string()),
                country: Some(raw.to_string()),
                ..Default::default()
            };
            assert_eq!(country_of(&p).map(|c| c.alpha2), Some(alpha2), "{raw}");
        }
    }

    /// An address with no recognised country tail yields nothing -
    /// we don't want to guess.
    #[test]
    fn nonsense_address_tails_are_ignored() {
        let p = place_with_address("42 Somewhere Lane");
        assert!(country_of(&p).is_none());
    }
}

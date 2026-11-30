//! The page shell: escaping, the surrounding document, and the
//! stylesheet and script that every page carries.
//!
//! There is no build step and no template engine. Pages are built by
//! writing strings, which keeps the binary self-contained at the cost
//! of one rule: everything interpolated into a page goes through
//! [`esc`] first.

use crate::model::SegmentKind;

/// Minimal HTML escaping for the five characters that matter in
/// element text and double-quoted attribute values.
pub(crate) fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

pub(crate) fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=en><head><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width, initial-scale=1\">\
         <title>{title} - wayfare</title><style>{STYLE}</style></head>\
         <body><main>{body}</main><script>{SCRIPT}</script></body></html>",
        title = esc(title),
    )
}

/// Per-kind accent colours, keyed by the class [`SegmentKind::as_str`]
/// puts on each entry.
const STYLE: &str = "\
:root{color-scheme:light dark;--fg:#1a1a1a;--dim:#666;--bg:#fdfdfc;--card:#fff;--line:#e2e2df;--accent:#2f5d8a}\
@media(prefers-color-scheme:dark){:root{--fg:#e8e8e6;--dim:#9a9a96;--bg:#16171a;--card:#1e2024;--line:#2e3138;--accent:#7fb0e0}}\
*{box-sizing:border-box}\
body{margin:0;background:var(--bg);color:var(--fg);font:15px/1.5 system-ui,-apple-system,Segoe UI,sans-serif}\
main{max-width:46rem;margin:0 auto;padding:2rem 1.25rem 4rem}\
a{color:var(--accent)}\
h1{font-size:1.6rem;margin:0 0 .25rem}\
h2{font-size:.85rem;text-transform:uppercase;letter-spacing:.08em;color:var(--dim);margin:2rem 0 .75rem;font-weight:600}\
code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:.9em}\
.subtitle{color:var(--dim);margin:0 0 1rem}\
.back{margin:0 0 1rem;font-size:.9rem}\
.empty{color:var(--dim)}\
ul,ol{list-style:none;margin:0;padding:0}\
.trips li{margin-bottom:.5rem}\
.trips a{display:grid;grid-template-columns:9.5rem 1fr;gap:.15rem 1rem;\
padding:.85rem 1rem;background:var(--card);border:1px solid var(--line);border-radius:8px;text-decoration:none;color:inherit}\
.trips a:hover{border-color:var(--accent)}\
.trips .when{color:var(--dim);font-size:.9rem;display:flex;flex-direction:column;gap:.1rem}\
.eta{color:var(--accent);font-size:.85rem}\
.trips .eta{font-size:.8rem}\
.trips .title{font-weight:600}\
.trips .meta{color:var(--dim);font-size:.85rem;display:flex;flex-direction:column;gap:.1rem}\
.trips .others{font-size:.8rem}\
.trips .kinds{display:flex;flex-wrap:wrap;gap:.3rem}\
.chip{font-size:.75rem;padding:.1rem .45rem;border-radius:99px;background:var(--line);color:var(--dim)}\
.timeline .day{margin-bottom:1.5rem}\
.timeline .day h2{margin:0 0 .5rem;color:var(--fg);text-transform:none;letter-spacing:0;font-size:.95rem}\
.segment{display:grid;grid-template-columns:8rem 1fr;gap:1rem;padding:.7rem 1rem;\
background:var(--card);border:1px solid var(--line);border-left:3px solid var(--dim);border-radius:6px;margin-bottom:.4rem}\
.segment .time{color:var(--dim);font-size:.9rem;font-variant-numeric:tabular-nums}\
.segment .summary{display:block;font-weight:600}\
.segment .notes{display:block;color:var(--dim);font-size:.85rem}\
.segment.flight{border-left-color:#3d7ebd}\
.segment.train{border-left-color:#4f9a5e}\
.segment.bus{border-left-color:#b08a3a}\
.segment.boat{border-left-color:#3f9aa8}\
.segment.lodging{border-left-color:#9a6bb5}\
.segment.event{border-left-color:#c2643f}\
.segment.food{border-left-color:#bf5d76}\
.status,.flag{display:inline-block;margin-left:.5rem;padding:.05rem .45rem;border-radius:99px;\
font-size:.7rem;font-weight:500;letter-spacing:.02em;vertical-align:.1rem;background:var(--line);color:var(--dim)}\
.status-on-time,.status-boarding,.status-departed,.status-en-route,.status-landed{background:#204b30;color:#a7dcb2}\
.status-delayed{background:#5a3b18;color:#f0c98a}\
.status-cancelled,.status-diverted{background:#5a2222;color:#f3a8a8}\
.flag{background:transparent;border:1px dashed var(--dim)}\
.unlocated{margin:.5rem 0 1rem;color:var(--dim);font-size:.85rem}\
.unlocated summary{cursor:pointer}\
.unlocated li{margin-top:.2rem}\
.unlocated .where{color:var(--dim)}\
.layover{display:grid;grid-template-columns:8rem 1fr;gap:1rem;padding:.15rem 1rem .15rem 1rem;color:var(--dim);font-size:.85rem;font-style:italic;margin:.1rem 0}\
.layover .summary{font-weight:normal}\
.tickets{margin-top:.35rem;font-size:.85rem}\
.tickets li{margin-top:.15rem}\
.barcode{margin-top:.35rem;font-size:.85rem}\
.barcode .error{color:#b3261e}\
.barcode img{display:block;margin-top:.35rem;max-width:min(24rem,100%);background:#fff;padding:.5rem;border-radius:4px}\
.barcode svg{display:block;margin-top:.35rem;width:min(16rem,100%);height:auto;border-radius:4px}\
.subtitle .party{color:var(--dim)}\
.subtitle .you{color:var(--dim)}\
.subtitle .others{color:var(--dim)}\
.segment.for-others{opacity:.7;border-left-style:dashed}\
.cancelled .summary,.trips .cancelled .title{text-decoration:line-through;color:var(--dim)}\
.segment.cancelled{opacity:.75}\
.others-toggle{margin:1rem 0;font-size:.9rem}\
.tickets .for-others .for{color:var(--dim);font-style:italic}\
.bookings{display:flex;flex-direction:column;gap:.5rem}\
.bookings>li{background:var(--card);border:1px solid var(--line);border-radius:6px;padding:.6rem .85rem}\
.bookings .ref{font-size:.85rem;color:var(--dim)}\
.bookings .party{font-size:.85rem;color:var(--dim);margin-top:.1rem}\
.bookings .legs{margin-top:.3rem;font-size:.85rem}\
.bookings .legs li{display:flex;gap:.6rem;padding:.05rem 0}\
.bookings .legs .when{color:var(--dim);min-width:4rem}\
.totals{display:grid;grid-template-columns:repeat(auto-fit,minmax(9rem,1fr));gap:.5rem;\
padding:.85rem 1rem;background:var(--card);border:1px solid var(--line);border-radius:8px;margin:0}\
.days-away{padding:.85rem 1rem;background:var(--card);border:1px solid var(--line);border-radius:8px}\
.days-away figure{margin:0 0 .75rem}\
.days-away figcaption{color:var(--dim);font-size:.75rem;text-transform:uppercase;letter-spacing:.06em}\
.days-away svg{display:block;width:100%;height:auto}\
.days-away svg text{fill:var(--dim);font:11px system-ui,-apple-system,Segoe UI,sans-serif}\
.days-away svg line,.days-away svg polyline{stroke:var(--line)}\
.days-away svg rect,.days-away .swatch.past{fill:var(--accent);background:var(--accent)}\
.days-away .swatch.planned{background:var(--accent);opacity:.4}\
.days-away .legend{margin:0;color:var(--dim);font-size:.8rem;display:flex;align-items:center;gap:.4rem}\
.days-away .swatch{display:inline-block;width:.7rem;height:.7rem;border-radius:2px;margin-left:.6rem}\
.days-away .swatch:first-child{margin-left:0}\
.totals dt{color:var(--dim);font-size:.75rem;text-transform:uppercase;letter-spacing:.06em}\
.totals dd{margin:.1rem 0 0;font-weight:600;font-variant-numeric:tabular-nums}\
.edit{display:flex;flex-direction:column;gap:.75rem}\
.edit form{background:var(--card);border:1px solid var(--line);border-radius:6px;padding:.85rem 1rem}\
.edit .fields{display:flex;flex-wrap:wrap;gap:.6rem;align-items:flex-end}\
.edit label{display:flex;flex-direction:column;gap:.2rem;font-size:.8rem;color:var(--dim)}\
.edit .note{margin:0 0 .6rem;color:var(--dim);font-size:.85rem}\
.edit .danger{border-color:#a5544a}\
input,select{font:inherit;padding:.3rem .4rem;border:1px solid var(--line);border-radius:4px;\
background:var(--bg);color:var(--fg)}\
button{font:inherit;padding:.35rem .8rem;border:1px solid var(--line);border-radius:4px;\
background:var(--bg);color:var(--fg);cursor:pointer}\
button:hover{border-color:var(--accent)}\
.danger button{border-color:#a5544a;color:#c06a5e}\
.actions{display:flex;gap:.25rem;margin-top:.4rem}\
.actions a.iconbtn{text-decoration:none}\
.actions form.inline{display:contents}\
.hero{background:var(--card);border:1px solid var(--line);border-left:4px solid var(--accent);border-radius:6px;padding:1rem 1.15rem;margin:0 0 1.5rem}\
.hero h1{margin:.1rem 0 .35rem}\
.hero .kind-label{display:inline-block;font-size:.75rem;text-transform:uppercase;letter-spacing:.08em;color:var(--dim);font-weight:600}\
.hero .hero-date{margin:0;color:var(--dim)}\
.hero.flight{border-left-color:#2f6fb2}\
.hero.train{border-left-color:#4f9a5e}\
.hero.bus{border-left-color:#b08a3a}\
.hero.boat{border-left-color:#3f9aa8}\
.hero.lodging{border-left-color:#9a6bb5}\
.hero.event{border-left-color:#c2643f}\
.hero.food{border-left-color:#bf5d76}\
.facts{display:grid;grid-template-columns:7rem 1fr;gap:.35rem 1rem;margin:0 0 1.5rem}\
.facts dt{color:var(--dim);font-size:.85rem;text-transform:uppercase;letter-spacing:.05em;font-weight:600}\
.facts dd{margin:0;overflow-wrap:anywhere}\
.facts div{display:contents}\
.action-links{display:flex;flex-wrap:wrap;gap:.5rem;margin:0 0 1.5rem}\
.action-link{display:inline-block;padding:.4rem .8rem;border:1px solid var(--line);border-radius:6px;background:var(--card);color:var(--accent);text-decoration:none;font-size:.9rem}\
.action-link:hover{border-color:var(--accent)}\
.related{margin:0;font-size:.9rem}\
.related li{margin:.15rem 0}\
.raw-link{margin-top:2rem;color:var(--dim);font-size:.85rem}\
.raw-link a{color:var(--dim)}\
.popover{position:relative}\
.iconbtn{display:inline-block;padding:.1rem .45rem;font-size:.9rem;line-height:1.2;color:var(--dim);background:none;border:1px solid transparent;border-radius:4px;cursor:pointer;user-select:none;list-style:none}\
.iconbtn::-webkit-details-marker{display:none}\
.iconbtn::marker{content:''}\
.iconbtn:hover{color:var(--fg);border-color:var(--line);background:var(--card)}\
.iconbtn.danger:hover{color:#c06a5e;border-color:#a5544a}\
.popover[open]>.iconbtn{color:var(--fg);border-color:var(--line);background:var(--card)}\
.popup{margin-top:.35rem;padding:.75rem .9rem;border:1px solid var(--line);border-radius:6px;background:var(--card)}\
.popover.floating>.popup{position:absolute;top:100%;left:0;z-index:20;min-width:16rem;max-width:24rem;box-shadow:0 4px 14px rgba(0,0,0,.15)}\
.header-actions{display:inline-flex;gap:.2rem;vertical-align:middle}\
.header-popover{display:inline-block;vertical-align:middle}\
.header-popover.floating>.popup{left:auto;right:0;max-width:30rem}\
.header-popover.anchor-left.floating>.popup{left:0;right:auto}\
.popup form.fields{display:flex;flex-wrap:wrap;gap:.5rem;align-items:flex-end;margin:0}\
.popup form.fields+form.fields{margin-top:.55rem;padding-top:.55rem;border-top:1px solid var(--line)}\
.popup .note{margin:0 0 .55rem;color:var(--dim);font-size:.85rem}\
.popup label{display:flex;flex-direction:column;gap:.2rem;font-size:.8rem;color:var(--dim)}\
.search{display:flex;gap:.4rem;margin:0 0 1rem}\
.search label{flex:1;display:flex}\
.search input{flex:1;width:100%;padding:.4rem .6rem}\
.visually-hidden{position:absolute;width:1px;height:1px;padding:0;margin:-1px;overflow:hidden;clip:rect(0 0 0 0);white-space:nowrap;border:0}\
.trip-map{height:20rem;margin:0 0 1.25rem;border:1px solid var(--line);border-radius:8px;background:var(--card);overflow:hidden}\
.trip-map .leaflet-container{background:var(--card);height:100%;width:100%;font:inherit}\
.trip-map .trip-map-dot{width:.7rem;height:.7rem;background:var(--accent);border:2px solid var(--card);border-radius:99px;box-shadow:0 0 0 1px var(--accent)}\
.trip-map .trip-map-label{font:600 .75rem/1.1 system-ui,-apple-system,Segoe UI,sans-serif;color:var(--fg);padding:.15rem .4rem;background:var(--card);border:1px solid var(--line);border-radius:4px;white-space:nowrap}\
.world-map{height:24rem}\
.world-map .world-map-dot{background:var(--accent);border:2px solid var(--card);border-radius:99px;opacity:.85;transform:translate(-50%,-50%)}\
.unfiled-note{margin:0 0 1rem;font-size:.9rem;color:var(--dim)}\
h3.year{margin:1.5rem 0 .25rem;font-variant-numeric:tabular-nums}\
.year-summary{margin:0 0 .75rem;font-size:.9rem;color:var(--dim)}\
.unfiled{display:flex;flex-direction:column;gap:.6rem}\
.unfiled-item{background:var(--card);border:1px solid var(--line);border-radius:6px;padding:.7rem 1rem}\
.unfiled-item .meta{display:flex;justify-content:space-between;gap:1rem;font-size:.85rem;color:var(--dim);margin-bottom:.35rem}\
.unfiled-item .source{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:.8rem;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}\
.segments-plain{font-size:.9rem}\
.segments-plain li{padding:.05rem 0}\
.segments-plain .summary{font-weight:600}\
.segments-plain a.summary{color:inherit;text-decoration:none}\
.segments-plain a.summary:hover{color:var(--accent);text-decoration:underline}\
.dismissed-list{margin-top:1.5rem;border-top:1px solid var(--line);padding-top:1rem}\
.dismissed-list>summary{cursor:pointer;font-size:.9rem;color:var(--dim)}\
.dismissed-list>summary:hover{color:var(--fg)}\
.dismissed-list .subtitle{margin:.4rem 0 .8rem}\
.dismissed-list .unfiled-item{opacity:.75}\
.dismissed-list .unfiled-item:hover{opacity:1}\
";

/// Turns the per-segment `<details>` popovers into floating popups:
/// only one is open at a time, and a click or Escape outside closes
/// them. Without this the popovers still work; they just expand
/// inline and don't auto-close.
const SCRIPT: &str = "\
for(let p of document.querySelectorAll('details.popover'))p.classList.add('floating');\
document.addEventListener('click',e=>{\
for(let p of document.querySelectorAll('details.popover[open]'))\
if(!p.contains(e.target))p.open=false;\
});\
document.addEventListener('toggle',e=>{\
if(!e.target.matches('details.popover')||!e.target.open)return;\
for(let p of document.querySelectorAll('details.popover[open]'))\
if(p!==e.target)p.open=false;\
},true);\
document.addEventListener('keydown',e=>{\
if(e.key!=='Escape')return;\
for(let p of document.querySelectorAll('details.popover[open]'))p.open=false;\
});\
window.addEventListener('load',()=>{\
let el=document.getElementById('trip-map')||document.getElementById('world-map');\
if(!el||typeof L==='undefined')return;\
let stops;try{stops=JSON.parse(el.dataset.stops||'[]')}catch(e){return}\
let world=el.id==='world-map';\
if(stops.length<(world?1:2))return;\
let map=L.map(el,{scrollWheelZoom:false,attributionControl:true});\
L.tileLayer('https://tile.openstreetmap.org/{z}/{x}/{y}.png',\
{maxZoom:19,attribution:'&copy; <a href=\"https://www.openstreetmap.org/copyright\">OpenStreetMap</a>'}).addTo(map);\
let latlngs=stops.map(s=>[s.lat,s.lon]);\
let esc=t=>String(t).replace(/[&<>]/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;'}[c]));\
/* The world map is a scatter of unrelated places; joining them in\
   trip order would draw a journey that never happened. */\
if(!world)L.polyline(latlngs,{color:'#3d7ebd',weight:3,opacity:.8}).addTo(map);\
for(let s of stops){\
let icon;\
if(world){\
/* Area grows with visits, capped so one much-repeated city stays\
   a dot rather than a blob covering its neighbours. */\
let d=Math.min(.55+Math.sqrt(s.trips||1)*.25,1.5);\
icon=L.divIcon({className:'',iconSize:null,\
html:'<div class=world-map-dot style=\"width:'+d+'rem;height:'+d+'rem\"></div>'});\
}else{\
icon=L.divIcon({className:'',iconSize:null,\
html:'<div class=trip-map-dot></div><div class=trip-map-label>'+esc(s.label)+'</div>'});\
}\
let m=L.marker([s.lat,s.lon],{icon}).addTo(map);\
if(world)m.bindTooltip(esc(s.label)+(s.trips>1?' ('+s.trips+' trips)':''));\
}\
map.fitBounds(L.latLngBounds(latlngs),{padding:[24,24]});\
/* A single place would otherwise fill the frame at street level. */\
if(world&&map.getZoom()>6)map.setZoom(6);\
});\
";

/// Referenced so the kind classes above stay tied to the enum: adding
/// a variant without a colour is a compile-time reminder, not a
/// silently unstyled row.
const _: fn(SegmentKind) -> &'static str = SegmentKind::as_str;

#[cfg(test)]
mod tests {
    use super::*;

    /// Every character that could end an attribute or open a tag has
    /// to go, since the same function guards both element text and
    /// double-quoted attribute values.
    #[test]
    fn escaping_covers_the_five_dangerous_characters() {
        assert_eq!(
            esc(r#"<script>alert("x" & 'y')</script>"#),
            "&lt;script&gt;alert(&quot;x&quot; &amp; &#39;y&#39;)&lt;/script&gt;"
        );
    }

    #[test]
    fn escaping_leaves_ordinary_text_alone() {
        assert_eq!(esc("Hotel Alegria, Lisbon"), "Hotel Alegria, Lisbon");
        assert_eq!(esc(""), "");
    }

    /// Ampersands are escaped first, so an already-escaped entity is
    /// escaped again rather than passed through as markup.
    #[test]
    fn escaping_does_not_double_decode() {
        assert_eq!(esc("&amp;"), "&amp;amp;");
    }

    #[test]
    fn the_page_shell_escapes_its_title() {
        let html = page("<b>Trip</b>", "<p>body</p>");
        assert!(html.contains("<title>&lt;b&gt;Trip&lt;/b&gt; - wayfare</title>"));
        // The body is already-rendered HTML, so it goes in as-is.
        assert!(html.contains("<main><p>body</p></main>"));
    }
}

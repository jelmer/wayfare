//! Groups the reservations and tickets mailsift extracts from email
//! into trips, and serves them as a timeline.
//!
//! mailsift files each booking independently, keyed by its own booking
//! reference. Nothing on disk says that a flight, a hotel and a
//! restaurant booking are the same weekend away. wayfare reads those
//! artifacts ([`store`]), gives them a typed shape ([`model`]), infers
//! the trips ([`trip`]), and renders them ([`web`]).

pub mod api;
pub mod barcode;
pub mod config;
pub mod country;
pub mod csrf;
pub mod edit;
pub mod email;
pub mod etag;
pub mod flight_status;
pub mod geocode;
mod html;
pub mod ical;
pub mod listen;
pub mod map;
pub mod model;
pub mod person;
pub mod stats;
pub mod store;
pub mod ticket_image;
pub mod trip;
pub mod trips;
pub mod web;

//! Author-side preparation of a signed, Google-hosted background image.

use base64::{
    Engine,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use ring::hmac;
use serde::Serialize;

use super::model::{MERCATOR_LATITUDE_LIMIT, wrap_longitude};
use crate::app::coverage_export::lat_to_world_y;

const WIDTH: u16 = 640;
const HEIGHT: u16 = 480;
const PADDING: f64 = 104.0;

#[derive(Default)]
pub(crate) struct GoogleMapsCredentials {
    pub api_key: String,
    pub signing_secret: String,
    pub satellite: bool,
}

impl GoogleMapsCredentials {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        let key = self.api_key.trim();
        if key.is_empty()
            || key.len() > 128
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err("Enter a valid Maps Static API key.");
        }
        self.decode_secret().map(|_| ())
    }

    fn decode_secret(&self) -> Result<Vec<u8>, &'static str> {
        let secret = self.signing_secret.trim();
        if secret.is_empty() || secret.len() > 128 {
            return Err("Enter the URL signing secret from Google Cloud.");
        }
        URL_SAFE
            .decode(secret)
            .or_else(|_| URL_SAFE_NO_PAD.decode(secret))
            .map_err(|_| "Enter the URL signing secret from Google Cloud.")
    }
}

#[derive(Serialize)]
pub(super) struct GoogleStaticPreview {
    url: String,
    center: [f64; 2],
    zoom: u32,
    width: u16,
    height: u16,
}

impl GoogleStaticPreview {
    pub(super) fn build(
        [[west, south], [east, north]]: [[f64; 2]; 2],
        credentials: &GoogleMapsCredentials,
    ) -> Result<Self, &'static str> {
        credentials.validate()?;
        let north = mercator_y(north);
        let south = mercator_y(south);
        let center_y = (north + south) / 2.0;
        let center = [
            rounded_coordinate(wrap_longitude((west + east) / 2.0)),
            rounded_coordinate(
                ((1.0 - 2.0 * center_y) * std::f64::consts::PI)
                    .sinh()
                    .atan()
                    .to_degrees(),
            ),
        ];
        let horizontal_scale = (f64::from(WIDTH) - PADDING) / ((east - west) / 360.0);
        let vertical_scale = (f64::from(HEIGHT) - PADDING) / (south - north);
        let zoom = (horizontal_scale.min(vertical_scale) / 256.0)
            .log2()
            .floor()
            .clamp(0.0, 17.0) as u32;
        let map_type = if credentials.satellite {
            "satellite"
        } else {
            "roadmap"
        };
        let [longitude, latitude] = center;
        let key = credentials.api_key.trim();
        let path = format!(
            "/maps/api/staticmap?center={latitude:.6},{longitude:.6}&zoom={zoom}&size={WIDTH}x{HEIGHT}&scale=2&maptype={map_type}&key={key}"
        );
        // Maps Static requests require this HMAC algorithm for URL signatures.
        let signing_key = hmac::Key::new(
            hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
            &credentials.decode_secret()?,
        );
        let signature = URL_SAFE.encode(hmac::sign(&signing_key, path.as_bytes()).as_ref());
        Ok(Self {
            url: format!("https://maps.googleapis.com{path}&signature={signature}"),
            center,
            zoom,
            width: WIDTH,
            height: HEIGHT,
        })
    }
}

fn mercator_y(latitude: f64) -> f64 {
    lat_to_world_y(
        latitude.clamp(-MERCATOR_LATITUDE_LIMIT, MERCATOR_LATITUDE_LIMIT),
        1.0,
    )
}

fn rounded_coordinate(degrees: f64) -> f64 {
    (degrees * 1_000_000.0).round() / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn google_static_preview_signs_the_exact_view_without_exporting_the_secret() {
        let credentials = GoogleMapsCredentials {
            api_key: "fixture_key".into(),
            signing_secret: "Zml4dHVyZS1zZWNyZXQ=".into(),
            satellite: false,
        };
        let preview =
            GoogleStaticPreview::build([[-0.22, -0.16], [0.22, 0.16]], &credentials).unwrap();
        assert_eq!(preview.zoom, 10);
        let (unsigned, signature) = preview.url.split_once("&signature=").unwrap();
        assert_eq!(
            unsigned,
            "https://maps.googleapis.com/maps/api/staticmap?center=0.000000,0.000000&zoom=10&size=640x480&scale=2&maptype=roadmap&key=fixture_key"
        );
        assert_eq!(signature, "oAiqCsdQZN8IJBQWoy48WJSVawM=");
        assert!(!preview.url.contains(&credentials.signing_secret));
    }

    #[test]
    fn google_static_preview_uses_short_dateline_extent_and_rejects_bad_credentials() {
        let mut credentials = GoogleMapsCredentials {
            api_key: "fixture_key".into(),
            signing_secret: "Zml4dHVyZS1zZWNyZXQ=".into(),
            satellite: true,
        };
        let preview =
            GoogleStaticPreview::build([[179.9, 51.0], [180.1, 52.0]], &credentials).unwrap();
        assert_eq!(preview.center[0], -180.0);
        assert!(preview.center[1] > 51.5 && preview.center[1] < 51.51);
        assert_eq!(preview.zoom, 8);
        assert!(preview.url.contains("&maptype=satellite&"));
        credentials.api_key.push('&');
        assert!(GoogleStaticPreview::build([[0.0, 0.0]; 2], &credentials).is_err());
        credentials.api_key.pop();
        credentials.signing_secret = "!".into();
        assert!(GoogleStaticPreview::build([[0.0, 0.0]; 2], &credentials).is_err());
    }
}

//! Cameras over HTTP — same functions as the mock's `cameras` module.

use super::client;
use crate::api::{ApiResult, Camera, CameraInput};

fn seg(id: &str) -> String {
    js_sys::encode_uri_component(id).into()
}

pub async fn list() -> ApiResult<Vec<Camera>> {
    client::get("/cameras").await
}

pub async fn get(id: &str) -> ApiResult<Camera> {
    client::get(&format!("/cameras/{}", seg(id))).await
}

pub async fn create(input: CameraInput) -> ApiResult<Camera> {
    client::post("/cameras", Some(&input)).await
}

pub async fn update(id: &str, input: CameraInput) -> ApiResult<Camera> {
    client::put(&format!("/cameras/{}", seg(id)), &input).await
}

pub async fn delete(id: &str) -> ApiResult<()> {
    client::delete(&format!("/cameras/{}", seg(id))).await
}

pub async fn set_enabled(id: &str, enabled: bool) -> ApiResult<Camera> {
    let action = if enabled { "enable" } else { "disable" };
    client::post(&format!("/cameras/{}/{action}", seg(id)), None::<&()>).await
}

pub async fn set_manual_recording(id: &str, on: bool) -> ApiResult<Camera> {
    let action = if on { "start" } else { "stop" };
    client::post(&format!("/cameras/{}/recording/{action}", seg(id)), None::<&()>).await
}

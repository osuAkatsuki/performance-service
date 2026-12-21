use axum::{
    body::Body,
    http::{Response, StatusCode},
    response::IntoResponse,
};

pub struct AppError(pub StatusCode);
pub type AppResult<T> = Result<T, AppError>;

impl IntoResponse for AppError {
    type Body = Body;
    type BodyError = <Self::Body as axum::body::HttpBody>::Error;

    fn into_response(self) -> Response<Self::Body> {
        Response::builder()
            .status(self.0)
            .body(Body::from(
                self.0.canonical_reason().unwrap_or("error").to_lowercase(),
            ))
            .unwrap()
    }
}

impl<E> From<E> for AppError
where
    E: Into<anyhow::Error>,
{
    fn from(_err: E) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

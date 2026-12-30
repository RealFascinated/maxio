use axum::response::{IntoResponse, Response};
use http::StatusCode;

#[derive(Debug)]
pub struct S3Error {
    pub code: S3ErrorCode,
    pub message: String,
    pub resource: Option<String>,
}

#[derive(Debug)]
pub enum S3ErrorCode {
    AccessDenied,
    BadDigest,
    BucketAlreadyOwnedByYou,
    BucketNotEmpty,
    InternalError,
    InvalidAccessKeyId,
    InvalidArgument,
    InvalidBucketName,
    InvalidRequest,
    IncompleteBody,
    InvalidPart,
    MalformedXML,
    NoSuchBucket,
    NoSuchKey,
    NoSuchUpload,
    NoSuchVersion,
    InvalidRange,
    NotImplemented,
    EntityTooSmall,
    NoSuchCORSConfiguration,
    NoSuchLifecycleConfiguration,
    NoSuchBucketPolicy,
    MalformedPolicy,
    PreconditionFailed,
    SignatureDoesNotMatch,
}

impl S3ErrorCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AccessDenied => "AccessDenied",
            Self::BadDigest => "BadDigest",
            Self::BucketAlreadyOwnedByYou => "BucketAlreadyOwnedByYou",
            Self::BucketNotEmpty => "BucketNotEmpty",
            Self::InternalError => "InternalError",
            Self::InvalidAccessKeyId => "InvalidAccessKeyId",
            Self::InvalidArgument => "InvalidArgument",
            Self::InvalidBucketName => "InvalidBucketName",
            Self::InvalidRequest => "InvalidRequest",
            Self::IncompleteBody => "IncompleteBody",
            Self::InvalidPart => "InvalidPart",
            Self::MalformedXML => "MalformedXML",
            Self::NoSuchBucket => "NoSuchBucket",
            Self::NoSuchKey => "NoSuchKey",
            Self::NoSuchUpload => "NoSuchUpload",
            Self::NoSuchVersion => "NoSuchVersion",
            Self::InvalidRange => "InvalidRange",
            Self::NotImplemented => "NotImplemented",
            Self::EntityTooSmall => "EntityTooSmall",
            Self::PreconditionFailed => "PreconditionFailed",
            Self::NoSuchCORSConfiguration => "NoSuchCORSConfiguration",
            Self::NoSuchLifecycleConfiguration => "NoSuchLifecycleConfiguration",
            Self::NoSuchBucketPolicy => "NoSuchBucketPolicy",
            Self::MalformedPolicy => "MalformedPolicy",
            Self::SignatureDoesNotMatch => "SignatureDoesNotMatch",
        }
    }

    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::AccessDenied | Self::InvalidAccessKeyId | Self::SignatureDoesNotMatch => {
                StatusCode::FORBIDDEN
            }
            Self::NoSuchBucket
            | Self::NoSuchKey
            | Self::NoSuchUpload
            | Self::NoSuchVersion
            | Self::NoSuchCORSConfiguration
            | Self::NoSuchLifecycleConfiguration
            | Self::NoSuchBucketPolicy => StatusCode::NOT_FOUND,
            Self::BucketAlreadyOwnedByYou | Self::BucketNotEmpty => StatusCode::CONFLICT,
            Self::InternalError => StatusCode::INTERNAL_SERVER_ERROR,
            Self::InvalidRange => StatusCode::RANGE_NOT_SATISFIABLE,
            Self::NotImplemented => StatusCode::NOT_IMPLEMENTED,
            Self::PreconditionFailed => StatusCode::PRECONDITION_FAILED,
            _ => StatusCode::BAD_REQUEST,
        }
    }
}

impl S3Error {
    fn new(code: S3ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            resource: None,
        }
    }

    pub fn internal(err: impl std::fmt::Display) -> Self {
        tracing::error!("Internal error: {}", err);
        Self::new(
            S3ErrorCode::InternalError,
            "We encountered an internal error. Please try again.",
        )
    }

    pub fn no_such_bucket(bucket: &str) -> Self {
        Self {
            resource: Some(format!("/{}", bucket)),
            ..Self::new(
                S3ErrorCode::NoSuchBucket,
                format!("The specified bucket does not exist: {}", bucket),
            )
        }
    }

    pub fn no_such_key(key: &str) -> Self {
        Self {
            resource: Some(key.to_string()),
            ..Self::new(S3ErrorCode::NoSuchKey, "The specified key does not exist.")
        }
    }

    pub fn no_such_upload(upload_id: &str) -> Self {
        Self {
            resource: Some(upload_id.to_string()),
            ..Self::new(
                S3ErrorCode::NoSuchUpload,
                "The specified multipart upload does not exist.",
            )
        }
    }

    pub fn bucket_already_owned(bucket: &str) -> Self {
        Self {
            resource: Some(format!("/{}", bucket)),
            ..Self::new(
                S3ErrorCode::BucketAlreadyOwnedByYou,
                format!(
                    "Your previous request to create the named bucket succeeded and you already own it: {}",
                    bucket
                ),
            )
        }
    }

    pub fn bucket_not_empty(bucket: &str) -> Self {
        Self {
            resource: Some(format!("/{}", bucket)),
            ..Self::new(
                S3ErrorCode::BucketNotEmpty,
                "The bucket you tried to delete is not empty.",
            )
        }
    }

    pub fn invalid_bucket_name(name: &str) -> Self {
        Self {
            resource: Some(format!("/{}", name)),
            ..Self::new(
                S3ErrorCode::InvalidBucketName,
                format!("The specified bucket is not valid: {}", name),
            )
        }
    }

    pub fn invalid_argument(msg: &str) -> Self {
        Self::new(S3ErrorCode::InvalidArgument, msg)
    }

    pub fn invalid_request(msg: &str) -> Self {
        Self::new(S3ErrorCode::InvalidRequest, msg)
    }

    pub fn bad_digest() -> Self {
        Self::new(
            S3ErrorCode::BadDigest,
            "The Content-MD5 you specified did not match what we received.",
        )
    }

    pub fn incomplete_body() -> Self {
        Self {
            code: S3ErrorCode::IncompleteBody,
            message: "You did not provide the number of bytes specified by the Content-Length HTTP header.".into(),
            resource: None,
        }
    }

    pub fn bad_checksum(algo: &str) -> Self {
        Self::new(
            S3ErrorCode::BadDigest,
            format!(
                "The {} checksum you specified did not match what we received.",
                algo
            ),
        )
    }

    pub fn malformed_xml() -> Self {
        Self::new(
            S3ErrorCode::MalformedXML,
            "The XML you provided was not well-formed.",
        )
    }

    pub fn invalid_part(msg: &str) -> Self {
        Self::new(S3ErrorCode::InvalidPart, msg)
    }

    pub fn entity_too_small() -> Self {
        Self::new(
            S3ErrorCode::EntityTooSmall,
            "Your proposed upload is smaller than the minimum allowed object size.",
        )
    }

    pub fn access_denied(msg: &str) -> Self {
        Self::new(S3ErrorCode::AccessDenied, msg)
    }

    pub fn signature_mismatch() -> Self {
        Self::new(
            S3ErrorCode::SignatureDoesNotMatch,
            "The request signature we calculated does not match the signature you provided.",
        )
    }

    pub fn invalid_access_key() -> Self {
        Self::new(
            S3ErrorCode::InvalidAccessKeyId,
            "The AWS Access Key Id you provided does not exist in our records.",
        )
    }

    pub fn no_such_version(version_id: &str) -> Self {
        Self {
            resource: Some(version_id.to_string()),
            ..Self::new(
                S3ErrorCode::NoSuchVersion,
                "The specified version does not exist.",
            )
        }
    }

    pub fn invalid_range() -> Self {
        Self::new(
            S3ErrorCode::InvalidRange,
            "The requested range is not satisfiable",
        )
    }

    pub fn not_implemented(msg: &str) -> Self {
        Self::new(S3ErrorCode::NotImplemented, msg)
    }

    pub fn no_such_cors_configuration() -> Self {
        Self::new(
            S3ErrorCode::NoSuchCORSConfiguration,
            "The CORS configuration does not exist",
        )
    }

    pub fn no_such_lifecycle_configuration() -> Self {
        Self::new(
            S3ErrorCode::NoSuchLifecycleConfiguration,
            "The lifecycle configuration does not exist",
        )
    }

    pub fn no_such_bucket_policy() -> Self {
        Self::new(
            S3ErrorCode::NoSuchBucketPolicy,
            "The bucket policy does not exist",
        )
    }

    pub fn malformed_policy(msg: &str) -> Self {
        Self::new(S3ErrorCode::MalformedPolicy, msg)
    }

    pub fn precondition_failed() -> Self {
        Self::new(
            S3ErrorCode::PreconditionFailed,
            "At least one of the pre-conditions you specified did not hold.",
        )
    }
}

impl IntoResponse for S3Error {
    fn into_response(self) -> Response {
        let resource = self.resource.as_deref().unwrap_or("");
        let request_id = uuid::Uuid::new_v4();
        let xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <Error>\
             <Code>{}</Code>\
             <Message>{}</Message>\
             <Resource>{}</Resource>\
             <RequestId>{}</RequestId>\
             <HostId>maxio</HostId>\
             </Error>",
            self.code.as_str(),
            quick_xml::escape::escape(&self.message),
            quick_xml::escape::escape(resource),
            request_id,
        );

        let status = self.code.status_code();
        (
            status,
            [
                ("content-type", "application/xml"),
                ("x-amz-request-id", &request_id.to_string()),
            ],
            xml,
        )
            .into_response()
    }
}

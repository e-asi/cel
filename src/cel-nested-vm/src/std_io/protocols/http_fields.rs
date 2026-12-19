use super::Value;
use http::{HeaderMap,HeaderName,HeaderValue,Method,StatusCode,Uri};

/// Best-effort parsed `Content-Length` hint for pre-sizing body receive buffers.
#[inline]
pub(super) fn content_length_hint(fields: &HeaderMap) -> Option<usize> {
    fields
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
}

/// Validate representation length on both sides of a bounded HTTP exchange.
/// HEAD and 304 metadata may describe the length of the selected representation.
pub(super) fn check_body(
    fields: &HeaderMap, size: usize, response: Option<(&Method, StatusCode)>,
) -> Result<(), String> {
    use http::header::CONTENT_LENGTH;
    let metadata = response.is_some_and(|(method, status)| {
        *method == Method::HEAD || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED)
    });
    if metadata && size != 0 {
        return Err("unexpected HTTP response body".into());
    }
    if fields.is_empty() {
        return Ok(());
    }
    if response.is_some_and(|(_, status)| status == StatusCode::NO_CONTENT) && fields.contains_key(CONTENT_LENGTH) {
        return Err("204 responses cannot contain content-length".into());
    }
    let mut expected = None;
    for value in fields.get_all(CONTENT_LENGTH) {
        let value = value.to_str().map_err(|_| "invalid HTTP content-length")?;
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err("invalid HTTP content-length".into());
        }
        let n = value.parse::<u64>().map_err(|_| "invalid HTTP content-length")?;
        if expected.replace(n).is_some_and(|prev| prev != n) {
            return Err("conflicting content-length".into());
        }
    }
    if !metadata && expected.is_some_and(|n| n != size as u64) {
        return Err("HTTP content-length differs from body length".into());
    }
    Ok(())
}

pub(super) fn headers(value:Value)->Result<HeaderMap,String>{
    let Value::Vector{elements,..}=value else{return Err("expected header pairs".into());};
    if elements.is_empty(){return Ok(HeaderMap::new());}
    let max_headers=celc_mir::http::max_http_headers();if elements.len()%2!=0 || elements.len()>max_headers.saturating_mul(2){return Err(format!("expected at most {max_headers} header pairs"));}
    let mut fields=HeaderMap::with_capacity(elements.len()/2);
    let mut it=elements.into_iter();
    while let Some(key)=it.next(){
        let (Value::Bytes(key),Some(Value::Bytes(value)))=(key,it.next()) else{return Err("expected binary header pair".into());};
        let key=HeaderName::from_bytes(&key).map_err(|e|e.to_string())?;
        let value=HeaderValue::from_bytes(&value).map_err(|e|e.to_string())?;
        if matches!(key.as_str(),"connection"|"transfer-encoding"|"upgrade"|"keep-alive"|"proxy-connection")
            || key=="te" && !value.as_bytes().eq_ignore_ascii_case(b"trailers") {
            return Err("connection-specific field in an HTTP/2 or HTTP/3 message".into());
        }
        fields.append(key,value);
    }
    Ok(fields)
}
fn message(mut elements:Vec<Value>,fields:&HeaderMap)->Value{
    elements.reserve(fields.len()*2);
    for (name,value) in fields{elements.push(Value::Bytes(celc_mir::sum_layout::SharedBytes::from_slice_pooled(name.as_str().as_bytes())));elements.push(Value::Bytes(celc_mir::sum_layout::SharedBytes::from_slice_pooled(value.as_bytes())));}
    Value::Vector{capacity:elements.len(),elements:elements.into()}
}
pub(super) fn response(status:StatusCode,fields:&HeaderMap,body:impl Into<celc_mir::sum_layout::SharedBytes>)->Value{
    message(vec![Value::Bytes(celc_mir::sum_layout::SharedBytes::from_slice_pooled(status.as_str().as_bytes())),Value::Bytes(body.into())],fields)
}
pub(super) fn request(method:&Method,uri:&Uri,fields:&HeaderMap,body:impl Into<celc_mir::sum_layout::SharedBytes>)->Value{
    message(vec![Value::Bytes(celc_mir::sum_layout::SharedBytes::from_slice_pooled(method.as_str().as_bytes())),Value::Bytes(celc_mir::sum_layout::SharedBytes::from_slice_pooled(uri.to_string().as_bytes())),Value::Bytes(body.into())],fields)
}

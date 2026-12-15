//! Unit tests for telling the server's report that one of our windows is gone from the other
//! errors of a request, which run without an X server.

use super::*;

const WINDOW: xproto::Window = 0x0120_0003;
/// A window that is not the one the requests are about, as the window manager's frame around it.
const FRAME: xproto::Window = 0x0040_0011;

/// An error as the server sends it, for the request with `major_opcode` and the value `bad_value`.
fn server_error(
    error_kind: ErrorKind,
    error_code: u8,
    major_opcode: u8,
    request_name: &'static str,
    bad_value: u32,
) -> LogicalError {
    LogicalError {
        error_kind,
        error_code,
        sequence: 77,
        bad_value,
        minor_opcode: 0,
        major_opcode,
        extension_name: None,
        request_name: Some(request_name),
    }
}

fn bad_window(
    major_opcode: u8,
    request_name: &'static str,
    window: xproto::Window,
) -> LogicalError {
    server_error(ErrorKind::Window, 3, major_opcode, request_name, window)
}

fn bad_drawable(
    major_opcode: u8,
    request_name: &'static str,
    window: xproto::Window,
) -> LogicalError {
    server_error(ErrorKind::Drawable, 9, major_opcode, request_name, window)
}

fn property_error(error: ReplyError) -> util::GetPropertyError {
    util::GetPropertyError::X11rbError(Arc::new(error))
}

#[test]
fn bad_window_or_bad_drawable_for_the_window_names_it_destroyed() {
    let translate = X11Error::X11(bad_window(40, "TranslateCoordinates", WINDOW));
    assert!(translate.names_destroyed_window(WINDOW));
    // `GetGeometry` takes a drawable: a window that does not exist is `BadDrawable`.
    let geometry = X11Error::X11(bad_drawable(14, "GetGeometry", WINDOW));
    assert!(geometry.names_destroyed_window(WINDOW));
}

#[test]
fn an_error_for_another_window_does_not_name_the_window_destroyed() {
    // The frame is gone, not the window.
    let query_tree = X11Error::X11(bad_window(15, "QueryTree", FRAME));
    assert!(!query_tree.names_destroyed_window(WINDOW));
    assert!(query_tree.names_destroyed_window(FRAME));
}

#[test]
fn other_errors_for_the_window_do_not_name_it_destroyed() {
    for error in [
        server_error(ErrorKind::Match, 8, 12, "ConfigureWindow", WINDOW),
        server_error(ErrorKind::Access, 10, 2, "ChangeWindowAttributes", WINDOW),
        server_error(ErrorKind::Value, 2, 12, "ConfigureWindow", WINDOW),
    ] {
        let kind = error.error_kind;
        assert!(!X11Error::X11(error).names_destroyed_window(WINDOW), "{kind:?}");
    }
    assert!(!X11Error::Connection(ConnectionError::UnknownError).names_destroyed_window(WINDOW));
    assert!(!X11Error::UnexpectedNull("XOpenIM").names_destroyed_window(WINDOW));
}

#[test]
fn a_property_read_names_the_window_destroyed_where_the_server_says_so() {
    let gone = property_error(ReplyError::X11Error(bad_window(20, "GetProperty", WINDOW)));
    assert!(gone.names_destroyed_window(WINDOW));
    assert!(!gone.names_destroyed_window(FRAME));
    assert!(X11Error::from(gone).names_destroyed_window(WINDOW));

    for error in [
        property_error(ReplyError::ConnectionError(ConnectionError::UnknownError)),
        util::GetPropertyError::Absent,
        util::GetPropertyError::TypeMismatch(xproto::AtomEnum::STRING.into()),
        util::GetPropertyError::FormatMismatch(8),
        util::GetPropertyError::Unknown,
    ] {
        assert!(!error.names_destroyed_window(WINDOW), "{error:?}");
        assert!(!X11Error::from(error).names_destroyed_window(WINDOW));
    }
}

#[test]
fn a_result_is_its_value_or_none_where_the_window_is_gone() {
    assert_eq!(Ok::<_, X11Error>(5).expect_unless_destroyed(WINDOW, "Failed"), Some(5));
    let gone: Result<u32, X11Error> = Err(X11Error::X11(bad_drawable(14, "GetGeometry", WINDOW)));
    assert_eq!(gone.expect_unless_destroyed(WINDOW, "Failed"), None);
}

#[test]
#[should_panic(expected = "Failed to get frame extents")]
fn any_other_error_panics_as_expect_does() {
    // The frame the hierarchy climbs through is gone, not the window.
    let frame_gone: Result<u32, X11Error> = Err(X11Error::X11(bad_window(15, "QueryTree", FRAME)));
    frame_gone.expect_unless_destroyed(WINDOW, "Failed to get frame extents");
}

#[test]
#[should_panic(expected = "Failed to get window geometry")]
fn a_lost_connection_panics_as_expect_does() {
    let lost: Result<u32, X11Error> = Err(X11Error::Connection(ConnectionError::UnknownError));
    lost.expect_unless_destroyed(WINDOW, "Failed to get window geometry");
}

#[test]
fn a_request_returns_the_server_s_error_where_the_window_is_gone() {
    let read: Result<u32, X11Error> = Ok(5);
    assert!(matches!(read.expect_or_os_error_if_destroyed(WINDOW, "Failed"), Ok(5)));

    let gone: Result<u32, X11Error> =
        Err(X11Error::X11(bad_window(40, "TranslateCoordinates", WINDOW)));
    let line = line!() + 1;
    let result = gone.expect_or_os_error_if_destroyed(WINDOW, "Failed");
    let Err(RequestError::Os(error)) = result else {
        panic!("the request did not return the server's error");
    };
    // The server's error, at the request's call site, as `os_error!` there would record it.
    let source = std::error::Error::source(&error).unwrap().downcast_ref::<X11Error>().unwrap();
    assert!(source.names_destroyed_window(WINDOW));
    assert!(error.to_string().starts_with(&format!("os error at {}:{line}: ", file!())), "{error}");
}

#[test]
#[should_panic(expected = "Failed to translate window coordinates")]
fn a_request_panics_for_an_error_naming_another_window() {
    let frame_gone: Result<u32, X11Error> = Err(X11Error::X11(bad_window(15, "QueryTree", FRAME)));
    let _ = frame_gone
        .expect_or_os_error_if_destroyed(WINDOW, "Failed to translate window coordinates");
}

#[test]
#[should_panic(expected = "Failed to get window geometry")]
fn a_request_panics_for_a_lost_connection() {
    let lost: Result<u32, X11Error> = Err(X11Error::Connection(ConnectionError::UnknownError));
    let _ = lost.expect_or_os_error_if_destroyed(WINDOW, "Failed to get window geometry");
}

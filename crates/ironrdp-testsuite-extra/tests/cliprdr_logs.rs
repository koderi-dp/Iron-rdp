//! What `Cliprdr` logs about a remote file list: never the names, which are the user's data.

use std::sync::{Arc, Mutex};

use ironrdp_cliprdr::CliprdrClient;
use ironrdp_cliprdr::backend::CliprdrBackend;
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags, ClipboardPdu,
    FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest, FormatDataResponse, FormatList,
    FormatListResponse, LockDataId, PackedFileList,
};
use ironrdp_svc::SvcProcessor as _;
use tracing_subscriber::layer::SubscriberExt as _;

#[derive(Debug)]
struct FileListBackend(Arc<Mutex<Vec<FileDescriptor>>>);

ironrdp_core::impl_as_any!(FileListBackend);

impl CliprdrBackend for FileListBackend {
    fn temporary_directory(&self) -> &str {
        ""
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
    }

    fn on_ready(&mut self) {}
    fn on_request_format_list(&mut self) {}
    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}
    fn on_remote_copy(&mut self, _: &[ClipboardFormat]) {}
    fn on_format_data_request(&mut self, _: FormatDataRequest) {}
    fn on_format_data_response(&mut self, _: FormatDataResponse<'_>) {}
    fn on_file_contents_request(&mut self, _: FileContentsRequest) {}
    fn on_file_contents_response(&mut self, _: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _: LockDataId) {}
    fn on_unlock(&mut self, _: LockDataId) {}

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], _: Option<u32>) {
        self.0.lock().unwrap().extend_from_slice(files);
    }
}

/// Every event `ironrdp_cliprdr` logs, as its level and all its fields' text.
#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<(tracing::Level, String)>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Events {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn core::fmt::Debug) {
                self.0.push_str(&format!(" {}={value:?}", field.name()));
            }
        }
        if event.metadata().target().starts_with("ironrdp_cliprdr") {
            let mut fields = Fields(String::new());
            event.record(&mut fields);
            self.0.lock().unwrap().push((*event.metadata().level(), fields.0));
        }
    }
}

// A folder's files arrive as "folder\name"; a hostile remote may send traversal or a bad name.
#[test]
fn a_remote_file_list_is_logged_without_its_names() {
    let events = Events::default();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(events.clone()));

    let received = Arc::new(Mutex::new(Vec::new()));
    let mut cliprdr = CliprdrClient::new(Box::new(FileListBackend(Arc::clone(&received))));
    let _: Vec<_> = cliprdr.initiate_copy(&[]).unwrap().into();
    let ok = ironrdp_core::encode_vec(&ClipboardPdu::FormatListResponse(FormatListResponse::Ok)).unwrap();
    let _: Vec<_> = cliprdr.process(&ok).unwrap();

    let file_list_format = ClipboardFormatId::new(0xC0BC);
    let formats = [ClipboardFormat::new(file_list_format).with_name(ClipboardFormatName::FILE_LIST)];
    let format_list = ClipboardPdu::FormatList(FormatList::new_unicode(&formats, true).unwrap());
    let _: Vec<_> = cliprdr
        .process(&ironrdp_core::encode_vec(&format_list).unwrap())
        .unwrap();
    let _: Vec<_> = cliprdr.initiate_paste(file_list_format).unwrap().into();

    let list = PackedFileList {
        files: vec![
            FileDescriptor::new("private-folder").with_file_size(0),
            FileDescriptor::new("private-folder\\private-name.txt").with_file_size(5),
            FileDescriptor::new("..\\..\\hostile-name.txt").with_file_size(5),
            FileDescriptor::new("..").with_file_size(5),
        ],
    };
    let response = ClipboardPdu::FormatDataResponse(FormatDataResponse::new_file_list(&list).unwrap());
    let _: Vec<_> = cliprdr.process(&ironrdp_core::encode_vec(&response).unwrap()).unwrap();

    // The list is still cleaned up as before.
    let received = received.lock().unwrap().clone();
    let names: Vec<_> = received
        .iter()
        .map(|f| (f.relative_path.as_deref(), f.name.as_str()))
        .collect();
    assert_eq!(
        names,
        [
            (None, "private-folder"),
            (Some("private-folder"), "private-name.txt"),
            (None, "hostile-name.txt"),
            (None, "unnamed_file"),
        ]
    );

    let events = events.0.lock().unwrap().clone();
    for (level, fields) in &events {
        for name in ["private", "hostile"] {
            assert!(!fields.contains(name), "a file name was logged at {level}: {fields}");
        }
    }
    // An ordinary relative path is no reason to warn; the traversal and the rejected name are.
    let warnings = events
        .iter()
        .filter(|(level, _)| *level == tracing::Level::WARN)
        .count();
    assert_eq!(warnings, 2, "{events:?}");
}

// Local files that cannot be offered (a name too long for the wire, an absolute path) are left out.
#[test]
fn local_files_left_out_of_a_copy_are_logged_without_their_names() {
    use ironrdp_cliprdr::pdu::{Capabilities, CapabilitySet, ClipboardProtocolVersion, GeneralCapabilitySet};

    let events = Events::default();
    let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(events.clone()));

    let mut cliprdr = CliprdrClient::new(Box::new(FileListBackend(Arc::default())));
    let capabilities = ClipboardPdu::Capabilities(Capabilities {
        capabilities: vec![CapabilitySet::General(GeneralCapabilitySet {
            version: ClipboardProtocolVersion::V2,
            general_flags: ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
                | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
                | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS,
        })],
    });
    for pdu in [capabilities, ClipboardPdu::MonitorReady] {
        let _: Vec<_> = cliprdr.process(&ironrdp_core::encode_vec(&pdu).unwrap()).unwrap();
    }
    let _: Vec<_> = cliprdr.initiate_copy(&[]).unwrap().into();
    let ok = ironrdp_core::encode_vec(&ClipboardPdu::FormatListResponse(FormatListResponse::Ok)).unwrap();
    let _: Vec<_> = cliprdr.process(&ok).unwrap();

    let files = vec![
        FileDescriptor::new("kept.txt").with_file_size(1),
        FileDescriptor::new(format!("private-{}", "x".repeat(300))).with_file_size(1),
        FileDescriptor::new("private-absolute.txt").with_relative_path("C:\\private-dir"),
    ];
    let _: Vec<_> = cliprdr.initiate_file_copy(files).unwrap().into();

    let events = events.0.lock().unwrap().clone();
    for (level, fields) in &events {
        assert!(
            !fields.contains("private"),
            "a file name was logged at {level}: {fields}"
        );
    }
    let warnings = events
        .iter()
        .filter(|(level, _)| *level == tracing::Level::WARN)
        .count();
    assert_eq!(warnings, 2, "{events:?}");
}

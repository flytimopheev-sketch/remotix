//! Перенаправление домашнего каталога и принтера через RDPDR.
//!
//! Канал RDPDR отдаёт Windows только при наличии RDPSND, поэтому оба канала
//! подключаются вместе (см. `rdp.rs`). Здесь реализована минимальная
//! серверная часть без libssh2/FreeRDP: один виртуальный диск с домашним
//! каталогом пользователя и один виртуальный PostScript-принтер. Готовое
//! задание отправляется в локальный CUPS (`lp`/`lpr`), а если CUPS недоступен
//! или отправка не удалась — сохраняется в `~/.local/share/remotix/prints`.
//!
//! Безопасность: все пути от сервера считаются относительными корня домашнего
//! каталога. `..`, абсолютные пути, буквы дисков и переходы через символические
//! ссылки за пределы корня отклоняются. Принтер принимает только
//! последовательность Create/Write/Close и ограничивает размер задания; печать
//! запускается без shell, с проверкой имени очереди и ограниченным ожиданием.

use std::collections::HashMap;
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_rdpdr::pdu::efs::{
    Boolean, Characteristics, ClientDriveQueryDirectoryResponse,
    ClientDriveQueryInformationResponse, ClientDriveQueryVolumeInformationResponse,
    ClientDriveSetInformationResponse, CreateDisposition, CreateOptions, DesiredAccess,
    DeviceCloseRequest, DeviceCloseResponse, DeviceControlRequest, DeviceControlResponse,
    DeviceCreateRequest, DeviceCreateResponse, DeviceIoRequest, DeviceIoResponse,
    DeviceReadRequest, DeviceReadResponse, DeviceWriteRequest, DeviceWriteResponse,
    FileAttributeTagInformation, FileAttributes, FileBasicInformation,
    FileBothDirectoryInformation, FileDirectoryInformation, FileFsAttributeInformation,
    FileFsDeviceInformation, FileFsFullSizeInformation, FileFsSizeInformation,
    FileFsVolumeInformation, FileFullDirectoryInformation, FileInformationClass,
    FileInformationClassLevel, FileNamesInformation, FileStandardInformation, FileSystemAttributes,
    FileSystemInformationClass, FileSystemInformationClassLevel, Information, NtStatus,
    PrinterIoRequest, ServerDeviceAnnounceResponse, ServerDriveIoRequest,
    ServerDriveLockControlRequest, ServerDriveNotifyChangeDirectoryRequest,
    ServerDriveQueryDirectoryRequest, ServerDriveQueryInformationRequest,
    ServerDriveQueryVolumeInformationRequest, ServerDriveSetInformationRequest,
};
use ironrdp_rdpdr::pdu::esc::{ScardCall, ScardIoCtlCode};
use ironrdp_rdpdr::pdu::RdpdrPdu;
use ironrdp_rdpdr::RdpdrBackend;
use ironrdp_svc::SvcMessage;

use crate::logging;

/// Идентификатор виртуального диска в RDPDR.
pub(crate) const DRIVE_DEVICE_ID: u32 = 1;
/// Идентификатор виртуального принтера в RDPDR.
pub(crate) const PRINTER_DEVICE_ID: u32 = 2;
/// Имя диска, которое увидит пользователь на удалённом рабочем столе.
pub(crate) const DRIVE_NAME: &str = "Remotix Home";
/// Имя очереди печати на удалённом рабочем столе.
pub(crate) const PRINTER_NAME: &str = "Remotix Printer";
/// Больше одного IRP чтения/записи за раз не выделяем: защита от 4 ГиБ.
const MAX_IO_SIZE: usize = 16 * 1024 * 1024;
/// Предельный размер одного задания печати.
const MAX_PRINT_JOB: u64 = 128 * 1024 * 1024;
/// Сколько ждём постановку задания в локальную очередь CUPS.
const PRINT_SUBMIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Сколько байт stderr команды печати сохраняем для журнала ошибки.
const PRINT_STDERR_LIMIT: u64 = 1024;
/// FILETIME эпохи Unix (100-нс интервалы между 1601-01-01 и 1970-01-01).
const UNIX_EPOCH_FILETIME: i64 = 116_444_736_000_000_000;

#[derive(Debug)]
struct DriveHandle {
    path: PathBuf,
    file: Option<File>,
    is_dir: bool,
    delete_on_close: bool,
    /// Содержимое каталога, подготовленное первым запросом перечисления.
    dir_entries: Option<Vec<PathBuf>>,
    dir_index: usize,
}

#[derive(Debug)]
struct PrintJob {
    file: File,
    path: PathBuf,
    bytes: u64,
    failed: bool,
}

/// RDPDR-backend с домашним каталогом и виртуальным PostScript-принтером.
///
/// Готовое задание печати отправляется локальному CUPS через `lp` или `lpr`
/// (без shell, с ограниченным временем ожидания). После успешной отправки
/// файл spool удаляется; при ошибке или отсутствии CUPS файл сохраняется в
/// `~/.local/share/remotix/prints` для ручной печати.
#[derive(Debug)]
pub(crate) struct FileRedirectionBackend {
    root: PathBuf,
    canonical_root: PathBuf,
    spool: PathBuf,
    printer: Option<LocalPrinter>,
    next_file_id: u32,
    drives: HashMap<u32, DriveHandle>,
    prints: HashMap<u32, PrintJob>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrintTool {
    Lp,
    Lpr,
}

impl PrintTool {
    fn name(self) -> &'static str {
        match self {
            PrintTool::Lp => "lp",
            PrintTool::Lpr => "lpr",
        }
    }
}

#[derive(Debug)]
struct LocalPrinter {
    program: PathBuf,
    tool: PrintTool,
    destination: Option<String>,
    timeout: Duration,
}

impl LocalPrinter {
    fn command(&self, job_path: &Path) -> Command {
        let mut command = Command::new(&self.program);
        if let Some(destination) = self.destination.as_deref() {
            match self.tool {
                PrintTool::Lp => {
                    command.arg("-d").arg(destination);
                }
                PrintTool::Lpr => {
                    command.arg("-P").arg(destination);
                }
            }
        }
        command.arg(job_path);
        command
    }

    fn label(&self) -> String {
        match self.destination.as_deref() {
            Some(destination) => format!("{} ({destination})", self.tool.name()),
            None => format!("{} (принтер по умолчанию)", self.tool.name()),
        }
    }
}

impl FileRedirectionBackend {
    /// Создаёт backend. `root` должен существовать; каталог печати создаётся.
    pub(crate) fn new(root: PathBuf, spool: PathBuf) -> io::Result<Self> {
        let printer = discover_local_printer();
        Self::new_with_printer(root, spool, printer)
    }

    fn new_with_printer(
        root: PathBuf,
        spool: PathBuf,
        printer: Option<LocalPrinter>,
    ) -> io::Result<Self> {
        let canonical_root = fs::canonicalize(&root)?;
        if !canonical_root.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "домашний каталог не является каталогом",
            ));
        }
        fs::create_dir_all(&spool)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&spool, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self {
            root,
            canonical_root,
            spool,
            printer,
            next_file_id: 0,
            drives: HashMap::new(),
            prints: HashMap::new(),
        })
    }

    /// Возвращает следующий свободный file_id (не 0, не занятый).
    fn next_id(&mut self) -> u32 {
        loop {
            self.next_file_id = self.next_file_id.wrapping_add(1);
            if self.next_file_id != 0
                && !self.drives.contains_key(&self.next_file_id)
                && !self.prints.contains_key(&self.next_file_id)
            {
                return self.next_file_id;
            }
        }
    }

    /// Преобразует путь протокола в путь на локальном диске, отсекая побег.
    fn resolve(&self, raw: &str) -> Result<PathBuf, NtStatus> {
        let relative = sanitize_relative_path(raw)?;
        let path = self.root.join(relative);
        self.ensure_contained(&path)?;
        Ok(path)
    }

    /// Проверяет существующую часть пути с учётом символических ссылок.
    fn ensure_contained(&self, path: &Path) -> Result<(), NtStatus> {
        let mut probe = path;
        loop {
            match probe.canonicalize() {
                Ok(canonical) => {
                    if canonical.starts_with(&self.canonical_root) {
                        return Ok(());
                    }
                    logging::rdp_warn("RDPDR: отклонён путь за пределы домашнего каталога");
                    return Err(NtStatus::ACCESS_DENIED);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let Some(parent) = probe.parent() else {
                        return Err(NtStatus::ACCESS_DENIED);
                    };
                    probe = parent;
                }
                Err(error) => return Err(io_status(&error)),
            }
        }
    }

    fn create_drive(&mut self, req: DeviceCreateRequest) -> Vec<SvcMessage> {
        match self.open_drive(&req) {
            Ok((file_id, information)) => vec![SvcMessage::from(RdpdrPdu::DeviceCreateResponse(
                DeviceCreateResponse {
                    device_io_reply: DeviceIoResponse::new(
                        req.device_io_request,
                        NtStatus::SUCCESS,
                    ),
                    file_id,
                    information,
                },
            ))],
            Err(status) => vec![SvcMessage::from(RdpdrPdu::DeviceCreateResponse(
                DeviceCreateResponse {
                    device_io_reply: DeviceIoResponse::new(req.device_io_request, status),
                    file_id: 0,
                    information: Information::FILE_OPENED,
                },
            ))],
        }
    }

    fn open_drive(&mut self, req: &DeviceCreateRequest) -> Result<(u32, Information), NtStatus> {
        let path = self.resolve(&req.path)?;
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(io_status(&error)),
        };
        let exists = metadata.is_some();
        let existing_is_dir = metadata.as_ref().is_some_and(fs::Metadata::is_dir);
        let want_dir = req
            .create_options
            .contains(CreateOptions::FILE_DIRECTORY_FILE)
            || (exists
                && existing_is_dir
                && !req
                    .create_options
                    .contains(CreateOptions::FILE_NON_DIRECTORY_FILE));

        if exists && want_dir && !existing_is_dir {
            return Err(NtStatus::NOT_A_DIRECTORY);
        }
        if exists && !want_dir && existing_is_dir {
            return Err(NtStatus::ACCESS_DENIED);
        }

        let is_open = req.create_disposition == CreateDisposition::FILE_OPEN;
        let is_create = req.create_disposition == CreateDisposition::FILE_CREATE;
        let is_overwrite = req.create_disposition == CreateDisposition::FILE_OVERWRITE;
        let is_overwrite_if = req.create_disposition == CreateDisposition::FILE_OVERWRITE_IF;
        let is_supersede = req.create_disposition == CreateDisposition::FILE_SUPERSEDE;

        if exists {
            if is_create {
                return Err(NtStatus::OBJECT_NAME_COLLISION);
            }
        } else if is_open || is_overwrite {
            return Err(NtStatus::NO_SUCH_FILE);
        }

        let mut information = Information::FILE_OPENED;
        if !exists {
            if want_dir {
                fs::create_dir(&path).map_err(|error| io_status(&error))?;
            } else {
                let file = new_file(&path)?;
                drop(file);
            }
            information = Information::FILE_SUPERSEDED;
        } else if !want_dir && (is_overwrite || is_overwrite_if || is_supersede) {
            let file = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&path)
                .map_err(|error| io_status(&error))?;
            drop(file);
            information = Information::FILE_OVERWRITTEN;
        }

        let wants_write = req.desired_access.intersects(
            DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE
                | DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY
                | DesiredAccess::FILE_WRITE_EA
                | DesiredAccess::FILE_WRITE_ATTRIBUTES
                | DesiredAccess::DELETE
                | DesiredAccess::GENERIC_WRITE
                | DesiredAccess::GENERIC_ALL,
        );
        let file = if want_dir {
            None
        } else {
            let mut options = OpenOptions::new();
            options.read(true).write(wants_write);
            Some(options.open(&path).map_err(|error| io_status(&error))?)
        };
        let file_id = self.next_id();
        let delete_on_close = req
            .create_options
            .contains(CreateOptions::FILE_DELETE_ON_CLOSE);
        self.drives.insert(
            file_id,
            DriveHandle {
                path,
                file,
                is_dir: want_dir,
                delete_on_close,
                dir_entries: None,
                dir_index: 0,
            },
        );
        Ok((file_id, information))
    }

    fn close_drive(&mut self, req: DeviceCloseRequest) -> Vec<SvcMessage> {
        let status = match self.drives.remove(&req.device_io_request.file_id) {
            None => NtStatus::NO_SUCH_FILE,
            Some(handle) => {
                let DriveHandle {
                    path,
                    file,
                    is_dir,
                    delete_on_close,
                    ..
                } = handle;
                drop(file);
                if delete_on_close {
                    let result = if is_dir {
                        fs::remove_dir(&path)
                    } else {
                        fs::remove_file(&path)
                    };
                    result.map_or_else(|error| io_status(&error), |()| NtStatus::SUCCESS)
                } else {
                    NtStatus::SUCCESS
                }
            }
        };
        vec![SvcMessage::from(RdpdrPdu::DeviceCloseResponse(
            DeviceCloseResponse {
                device_io_response: DeviceIoResponse::new(req.device_io_request, status),
            },
        ))]
    }

    fn read_drive(&mut self, req: DeviceReadRequest) -> Vec<SvcMessage> {
        let length = usize::try_from(req.length).unwrap_or(usize::MAX);
        let mut final_status = if length > MAX_IO_SIZE {
            NtStatus::NOT_SUPPORTED
        } else {
            NtStatus::SUCCESS
        };
        let mut data = Vec::new();
        if final_status == NtStatus::SUCCESS {
            match self.drives.get_mut(&req.device_io_request.file_id) {
                Some(handle) => match handle.file.as_mut() {
                    Some(file) => {
                        if let Err(error) = file.seek(SeekFrom::Start(req.offset)) {
                            final_status = io_status(&error);
                        } else {
                            data.resize(length, 0);
                            match file.read(&mut data) {
                                Ok(read) => data.truncate(read),
                                Err(error) => {
                                    final_status = io_status(&error);
                                    data.clear();
                                }
                            }
                        }
                    }
                    None => final_status = NtStatus::ACCESS_DENIED,
                },
                None => final_status = NtStatus::NO_SUCH_FILE,
            }
        }
        vec![SvcMessage::from(RdpdrPdu::DeviceReadResponse(
            DeviceReadResponse {
                device_io_reply: DeviceIoResponse::new(req.device_io_request, final_status),
                read_data: data,
            },
        ))]
    }

    fn write_drive(&mut self, req: DeviceWriteRequest) -> Vec<SvcMessage> {
        let mut written = 0u32;
        let status = if req.write_data.len() > MAX_IO_SIZE {
            NtStatus::NOT_SUPPORTED
        } else {
            match self.drives.get_mut(&req.device_io_request.file_id) {
                Some(handle) => match handle.file.as_mut() {
                    Some(file) => {
                        let result = file
                            .seek(SeekFrom::Start(req.offset))
                            .and_then(|_| file.write_all(&req.write_data))
                            .and_then(|()| file.flush());
                        match result {
                            Ok(()) => {
                                written = u32::try_from(req.write_data.len()).unwrap_or(0);
                                NtStatus::SUCCESS
                            }
                            Err(error) => io_status(&error),
                        }
                    }
                    None => NtStatus::ACCESS_DENIED,
                },
                None => NtStatus::NO_SUCH_FILE,
            }
        };
        vec![SvcMessage::from(RdpdrPdu::DeviceWriteResponse(
            DeviceWriteResponse {
                device_io_reply: DeviceIoResponse::new(req.device_io_request, status),
                length: written,
            },
        ))]
    }

    fn query_information(&mut self, req: ServerDriveQueryInformationRequest) -> Vec<SvcMessage> {
        let Some(handle) = self.drives.get(&req.device_io_request.file_id) else {
            return query_info_error(req.device_io_request, NtStatus::NO_SUCH_FILE);
        };
        let metadata = match fs::metadata(&handle.path) {
            Ok(metadata) => metadata,
            Err(error) => return query_info_error(req.device_io_request, io_status(&error)),
        };
        let name = handle.path.file_name().map_or_else(
            || "\\".to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        let attributes = file_attributes(&metadata, &name);
        let buffer = if req.file_info_class_lvl == FileInformationClassLevel::FILE_BASIC_INFORMATION
        {
            Some(FileInformationClass::Basic(FileBasicInformation {
                creation_time: metadata_time(metadata.created().ok()),
                last_access_time: metadata_time(metadata.accessed().ok()),
                last_write_time: metadata_time(metadata.modified().ok()),
                change_time: metadata_time(metadata.modified().ok()),
                file_attributes: attributes,
            }))
        } else if req.file_info_class_lvl == FileInformationClassLevel::FILE_STANDARD_INFORMATION {
            let size = if metadata.is_dir() { 0 } else { metadata.len() };
            let allocation_size = size.saturating_add(4095) & !4095;
            Some(FileInformationClass::Standard(FileStandardInformation {
                allocation_size: i64::try_from(allocation_size).unwrap_or(i64::MAX),
                end_of_file: i64::try_from(size).unwrap_or(i64::MAX),
                number_of_links: 1,
                delete_pending: if handle.delete_on_close {
                    Boolean::True
                } else {
                    Boolean::False
                },
                directory: if metadata.is_dir() {
                    Boolean::True
                } else {
                    Boolean::False
                },
            }))
        } else if req.file_info_class_lvl
            == FileInformationClassLevel::FILE_ATTRIBUTE_TAG_INFORMATION
        {
            Some(FileInformationClass::AttributeTag(
                FileAttributeTagInformation {
                    file_attributes: attributes,
                    reparse_tag: 0,
                },
            ))
        } else {
            None
        };
        let status = if buffer.is_some() {
            NtStatus::SUCCESS
        } else {
            NtStatus::NOT_SUPPORTED
        };
        vec![SvcMessage::from(
            RdpdrPdu::ClientDriveQueryInformationResponse(ClientDriveQueryInformationResponse {
                device_io_response: DeviceIoResponse::new(req.device_io_request, status),
                buffer,
            }),
        )]
    }

    fn query_directory(&mut self, req: ServerDriveQueryDirectoryRequest) -> Vec<SvcMessage> {
        let file_id = req.device_io_request.file_id;
        let Some((handle_path, is_dir)) = self
            .drives
            .get(&file_id)
            .map(|handle| (handle.path.clone(), handle.is_dir))
        else {
            return query_dir_error(req.device_io_request, NtStatus::NO_SUCH_FILE);
        };
        if !is_dir {
            return query_dir_error(req.device_io_request, NtStatus::NOT_A_DIRECTORY);
        }

        if req.initial_query != 0 {
            let entries = match self.build_dir_listing(&handle_path, &req.path) {
                Ok(entries) => entries,
                Err(status) => return query_dir_error(req.device_io_request, status),
            };
            if let Some(handle) = self.drives.get_mut(&file_id) {
                handle.dir_entries = Some(entries);
                handle.dir_index = 0;
            }
        }

        let Some(path) = ({
            let Some(handle) = self.drives.get(&file_id) else {
                return query_dir_error(req.device_io_request, NtStatus::NO_SUCH_FILE);
            };
            let Some(entries) = handle.dir_entries.as_ref() else {
                return query_dir_error(req.device_io_request, NtStatus::NO_SUCH_FILE);
            };
            entries.get(handle.dir_index).cloned()
        }) else {
            return query_dir_error(req.device_io_request, NtStatus::NO_MORE_FILES);
        };
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => return query_dir_error(req.device_io_request, io_status(&error)),
        };
        if let Err(status) = self.ensure_contained(&path) {
            return query_dir_error(req.device_io_request, status);
        }
        if let Some(handle) = self.drives.get_mut(&file_id) {
            handle.dir_index = handle.dir_index.saturating_add(1);
        }
        let name = path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let attributes = file_attributes(&metadata, &name);
        let creation = metadata_time(metadata.created().ok());
        let accessed = metadata_time(metadata.accessed().ok());
        let modified = metadata_time(metadata.modified().ok());
        let size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
        let information = match req.file_info_class_lvl {
            FileInformationClassLevel::FILE_DIRECTORY_INFORMATION => {
                FileInformationClass::Directory(FileDirectoryInformation::new(
                    creation, accessed, modified, modified, size, attributes, name,
                ))
            }
            FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION => {
                FileInformationClass::FullDirectory(FileFullDirectoryInformation::new(
                    creation, accessed, modified, modified, size, attributes, name,
                ))
            }
            FileInformationClassLevel::FILE_NAMES_INFORMATION => {
                FileInformationClass::Names(FileNamesInformation::new(name))
            }
            _ => FileInformationClass::BothDirectory(FileBothDirectoryInformation::new(
                creation, accessed, modified, modified, size, attributes, name,
            )),
        };
        vec![SvcMessage::from(
            RdpdrPdu::ClientDriveQueryDirectoryResponse(ClientDriveQueryDirectoryResponse {
                device_io_reply: DeviceIoResponse::new(req.device_io_request, NtStatus::SUCCESS),
                buffer: Some(information),
            }),
        )]
    }

    fn build_dir_listing(
        &self,
        handle_path: &Path,
        raw_query: &str,
    ) -> Result<Vec<PathBuf>, NtStatus> {
        let query = raw_query.replace('\\', "/");
        let query = query.trim_matches('/');
        let (directory, pattern) = if query.is_empty() {
            (handle_path.to_path_buf(), None)
        } else if let Some((parent, last)) = query.rsplit_once('/') {
            let directory = self.resolve(parent)?;
            (directory, has_glob(last).then(|| last.to_string()))
        } else if has_glob(query) {
            (handle_path.to_path_buf(), Some(query.to_string()))
        } else {
            let candidate = self.resolve(query)?;
            if candidate.is_dir() {
                (candidate, None)
            } else {
                let directory = candidate
                    .parent()
                    .map_or_else(|| handle_path.to_path_buf(), Path::to_path_buf);
                let name = candidate
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned());
                (directory, name)
            }
        };
        let directory = if directory.is_dir() {
            directory
        } else {
            return Err(NtStatus::NOT_A_DIRECTORY);
        };
        let mut entries = Vec::new();
        for entry in fs::read_dir(&directory).map_err(|error| io_status(&error))? {
            let entry = entry.map_err(|error| io_status(&error))?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if !pattern
                .as_deref()
                .is_none_or(|pattern| glob_match(pattern, &name))
            {
                continue;
            }
            if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink())
                && self.ensure_contained(&path).is_err()
            {
                logging::rdp_warn("RDPDR: пропущена ссылка за пределы домашнего каталога");
                continue;
            }
            entries.push(path);
        }
        entries.sort_by(|left, right| {
            let left = left
                .file_name()
                .map(|name| name.to_string_lossy().to_lowercase());
            let right = right
                .file_name()
                .map(|name| name.to_string_lossy().to_lowercase());
            left.cmp(&right)
        });
        Ok(entries)
    }

    fn query_volume(&self, req: ServerDriveQueryVolumeInformationRequest) -> Vec<SvcMessage> {
        const TOTAL_UNITS: i64 = 268_435_456; // 1 ТиБ по 4 КиБ
        const FREE_UNITS: i64 = 134_217_728; // 512 ГиБ по 4 КиБ
        let buffer = if req.fs_info_class_lvl
            == FileSystemInformationClassLevel::FILE_FS_VOLUME_INFORMATION
        {
            Some(FileSystemInformationClass::FileFsVolumeInformation(
                FileFsVolumeInformation {
                    volume_creation_time: 0,
                    volume_serial_number: 0x524D_5458,
                    supports_objects: Boolean::False,
                    volume_label: "Remotix".to_string(),
                },
            ))
        } else if req.fs_info_class_lvl == FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION
        {
            Some(FileSystemInformationClass::FileFsSizeInformation(
                FileFsSizeInformation {
                    total_alloc_units: TOTAL_UNITS,
                    available_alloc_units: FREE_UNITS,
                    sectors_per_alloc_unit: 8,
                    bytes_per_sector: 512,
                },
            ))
        } else if req.fs_info_class_lvl
            == FileSystemInformationClassLevel::FILE_FS_FULL_SIZE_INFORMATION
        {
            Some(FileSystemInformationClass::FileFsFullSizeInformation(
                FileFsFullSizeInformation {
                    total_alloc_units: TOTAL_UNITS,
                    caller_available_alloc_units: FREE_UNITS,
                    actual_available_alloc_units: FREE_UNITS,
                    sectors_per_alloc_unit: 8,
                    bytes_per_sector: 512,
                },
            ))
        } else if req.fs_info_class_lvl
            == FileSystemInformationClassLevel::FILE_FS_ATTRIBUTE_INFORMATION
        {
            Some(FileSystemInformationClass::FileFsAttributeInformation(
                FileFsAttributeInformation {
                    file_system_attributes: FileSystemAttributes::FILE_CASE_SENSITIVE_SEARCH
                        | FileSystemAttributes::FILE_CASE_PRESERVED_NAMES
                        | FileSystemAttributes::FILE_UNICODE_ON_DISK,
                    max_component_name_len: 255,
                    file_system_name: "REMOTIX".to_string(),
                },
            ))
        } else if req.fs_info_class_lvl
            == FileSystemInformationClassLevel::FILE_FS_DEVICE_INFORMATION
        {
            Some(FileSystemInformationClass::FileFsDeviceInformation(
                FileFsDeviceInformation {
                    device_type: 0x0000_0007, // FILE_DEVICE_DISK
                    characteristics: Characteristics::FILE_REMOTE_DEVICE
                        | Characteristics::FILE_DEVICE_IS_MOUNTED,
                },
            ))
        } else {
            None
        };
        let status = if buffer.is_some() {
            NtStatus::SUCCESS
        } else {
            NtStatus::NOT_SUPPORTED
        };
        vec![SvcMessage::from(
            RdpdrPdu::ClientDriveQueryVolumeInformationResponse(
                ClientDriveQueryVolumeInformationResponse::new(
                    req.device_io_request,
                    status,
                    buffer,
                ),
            ),
        )]
    }

    fn set_information(
        &mut self,
        req: ServerDriveSetInformationRequest,
    ) -> PduResult<Vec<SvcMessage>> {
        let status = self.apply_set_information(&req);
        let response = ClientDriveSetInformationResponse::new(&req, status)
            .map_err(|error| ironrdp_pdu::encode_err!(error))?;
        Ok(vec![SvcMessage::from(
            RdpdrPdu::ClientDriveSetInformationResponse(response),
        )])
    }

    fn apply_set_information(&mut self, req: &ServerDriveSetInformationRequest) -> NtStatus {
        let file_id = req.device_io_request.file_id;
        if let FileInformationClass::Rename(info) = &req.set_buffer {
            let Some(source) = self.drives.get(&file_id).map(|handle| handle.path.clone()) else {
                return NtStatus::NO_SUCH_FILE;
            };
            let target = match self.resolve(&info.file_name) {
                Ok(target) => target,
                Err(status) => return status,
            };
            let replace = info.replace_if_exists == Boolean::True;
            if target.exists() && !replace {
                return NtStatus::OBJECT_NAME_COLLISION;
            }
            if target.exists() {
                let result = if target.is_dir() {
                    fs::remove_dir(&target)
                } else {
                    fs::remove_file(&target)
                };
                if let Err(error) = result {
                    return io_status(&error);
                }
            }
            match fs::rename(&source, &target) {
                Ok(()) => {
                    if let Some(handle) = self.drives.get_mut(&file_id) {
                        handle.path = target;
                    }
                    NtStatus::SUCCESS
                }
                Err(error) => io_status(&error),
            }
        } else {
            let Some(handle) = self.drives.get_mut(&file_id) else {
                return NtStatus::NO_SUCH_FILE;
            };
            match &req.set_buffer {
                FileInformationClass::Basic(info) => set_basic_information(&handle.path, info)
                    .map_or_else(|error| io_status(&error), |()| NtStatus::SUCCESS),
                FileInformationClass::EndOfFile(info) => {
                    if handle.is_dir {
                        return NtStatus::ACCESS_DENIED;
                    }
                    let Some(file) = handle.file.as_mut() else {
                        return NtStatus::ACCESS_DENIED;
                    };
                    u64::try_from(info.end_of_file)
                        .ok()
                        .and_then(|size| file.set_len(size).ok())
                        .map_or(NtStatus::UNSUCCESSFUL, |()| NtStatus::SUCCESS)
                }
                FileInformationClass::Disposition(info) => {
                    handle.delete_on_close = info.delete_pending != 0;
                    NtStatus::SUCCESS
                }
                FileInformationClass::Allocation(_) => NtStatus::SUCCESS,
                _ => NtStatus::NOT_SUPPORTED,
            }
        }
    }

    fn handle_printer(&mut self, req: PrinterIoRequest) -> Vec<SvcMessage> {
        match req {
            PrinterIoRequest::Create(req) => self.create_print_job(&req),
            PrinterIoRequest::Write(req) => self.write_print_job(&req),
            PrinterIoRequest::Close(req) => self.close_print_job(&req),
        }
    }

    fn create_print_job(&mut self, req: &DeviceCreateRequest) -> Vec<SvcMessage> {
        let file_id = self.next_id();
        let name = print_job_name(&req.path, file_id);
        let path = self.spool.join(name);
        let result = {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            options.open(&path)
        };
        match result {
            Ok(file) => {
                self.prints.insert(
                    file_id,
                    PrintJob {
                        file,
                        path,
                        bytes: 0,
                        failed: false,
                    },
                );
                vec![SvcMessage::from(RdpdrPdu::DeviceCreateResponse(
                    DeviceCreateResponse {
                        device_io_reply: DeviceIoResponse::new(
                            req.device_io_request.clone(),
                            NtStatus::SUCCESS,
                        ),
                        file_id,
                        information: Information::FILE_OPENED,
                    },
                ))]
            }
            Err(error) => vec![SvcMessage::from(RdpdrPdu::DeviceCreateResponse(
                DeviceCreateResponse {
                    device_io_reply: DeviceIoResponse::new(
                        req.device_io_request.clone(),
                        io_status(&error),
                    ),
                    file_id: 0,
                    information: Information::FILE_OPENED,
                },
            ))],
        }
    }

    fn write_print_job(&mut self, req: &DeviceWriteRequest) -> Vec<SvcMessage> {
        let write_length = u64::try_from(req.write_data.len()).unwrap_or(u64::MAX);
        let length = u32::try_from(req.write_data.len()).unwrap_or(0);
        let status = match self.prints.get_mut(&req.device_io_request.file_id) {
            Some(job) => {
                let write_end = req.offset.saturating_add(write_length);
                if job.failed || write_end > MAX_PRINT_JOB {
                    job.failed = true;
                    NtStatus::UNSUCCESSFUL
                } else {
                    let result = job
                        .file
                        .seek(SeekFrom::Start(req.offset))
                        .and_then(|_| job.file.write_all(&req.write_data));
                    match result {
                        Ok(()) => {
                            job.bytes = job.bytes.max(write_end);
                            NtStatus::SUCCESS
                        }
                        Err(error) => {
                            job.failed = true;
                            io_status(&error)
                        }
                    }
                }
            }
            None => NtStatus::NO_SUCH_FILE,
        };
        vec![SvcMessage::from(RdpdrPdu::DeviceWriteResponse(
            DeviceWriteResponse {
                device_io_reply: DeviceIoResponse::new(req.device_io_request.clone(), status),
                length: if status == NtStatus::SUCCESS {
                    length
                } else {
                    0
                },
            },
        ))]
    }

    fn close_print_job(&mut self, req: &DeviceCloseRequest) -> Vec<SvcMessage> {
        let status = match self.prints.remove(&req.device_io_request.file_id) {
            None => NtStatus::NO_SUCH_FILE,
            Some(job) => {
                let PrintJob {
                    mut file,
                    path,
                    bytes,
                    failed,
                } = job;
                let result = file.flush().and_then(|()| file.sync_all());
                drop(file);
                if failed || result.is_err() || bytes == 0 {
                    let _ = fs::remove_file(&path);
                    if failed || result.is_err() {
                        NtStatus::UNSUCCESSFUL
                    } else {
                        NtStatus::SUCCESS
                    }
                } else {
                    match self.printer.as_ref() {
                        None => {
                            logging::rdp_warn(&format!(
                                "RDPDR: локальный CUPS (lp/lpr) не найден; задание печати \
                                 сохранено в {}",
                                path.display()
                            ));
                            NtStatus::SUCCESS
                        }
                        Some(printer) => match submit_print_job(printer, &path) {
                            Ok(()) => {
                                if let Err(error) = fs::remove_file(&path) {
                                    logging::rdp_warn(&format!(
                                        "RDPDR: задание напечатано, но не удалось удалить \
                                         временный файл {}: {error}",
                                        path.display()
                                    ));
                                }
                                logging::rdp_info(&format!(
                                    "RDPDR: задание печати отправлено на локальный принтер {}",
                                    printer.label()
                                ));
                                NtStatus::SUCCESS
                            }
                            Err(error) => {
                                logging::rdp_warn(&format!(
                                    "RDPDR: не удалось отправить задание на локальный принтер \
                                     {}: {error}; файл сохранён в {}",
                                    printer.label(),
                                    path.display()
                                ));
                                NtStatus::UNSUCCESSFUL
                            }
                        },
                    }
                }
            }
        };
        vec![SvcMessage::from(RdpdrPdu::DeviceCloseResponse(
            DeviceCloseResponse {
                device_io_response: DeviceIoResponse::new(req.device_io_request.clone(), status),
            },
        ))]
    }
}

impl_as_any!(FileRedirectionBackend);

impl RdpdrBackend for FileRedirectionBackend {
    fn handle_server_device_announce_response(
        &mut self,
        pdu: ServerDeviceAnnounceResponse,
    ) -> PduResult<()> {
        if pdu.result_code == NtStatus::SUCCESS {
            logging::rdp_info(&format!(
                "RDPDR: сервер принял устройство device_id={}",
                pdu.device_id
            ));
        } else {
            logging::rdp_warn(&format!(
                "RDPDR: сервер отклонил устройство device_id={} (статус {:?})",
                pdu.device_id, pdu.result_code
            ));
        }
        Ok(())
    }

    fn handle_scard_call(
        &mut self,
        _req: DeviceControlRequest<ScardIoCtlCode>,
        _call: ScardCall,
    ) -> PduResult<()> {
        Ok(())
    }

    fn handle_drive_io_request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        let messages = match req {
            ServerDriveIoRequest::ServerCreateDriveRequest(req) => self.create_drive(req),
            ServerDriveIoRequest::DeviceCloseRequest(req) => self.close_drive(req),
            ServerDriveIoRequest::DeviceReadRequest(req) => self.read_drive(req),
            ServerDriveIoRequest::DeviceWriteRequest(req) => self.write_drive(req),
            ServerDriveIoRequest::ServerDriveQueryInformationRequest(req) => {
                self.query_information(req)
            }
            ServerDriveIoRequest::ServerDriveQueryDirectoryRequest(req) => {
                self.query_directory(req)
            }
            ServerDriveIoRequest::ServerDriveQueryVolumeInformationRequest(req) => {
                self.query_volume(req)
            }
            ServerDriveIoRequest::ServerDriveSetInformationRequest(req) => {
                return self.set_information(req)
            }
            ServerDriveIoRequest::DeviceControlRequest(req) => {
                vec![SvcMessage::from(RdpdrPdu::DeviceControlResponse(
                    DeviceControlResponse::new(req, NtStatus::SUCCESS, None),
                ))]
            }
            ServerDriveIoRequest::ServerDriveLockControlRequest(req) => lock_control_response(&req),
            ServerDriveIoRequest::ServerDriveNotifyChangeDirectoryRequest(req) => {
                notify_change_response(&req)
            }
        };
        Ok(messages)
    }

    fn handle_printer_io_request(&mut self, req: PrinterIoRequest) -> PduResult<Vec<SvcMessage>> {
        Ok(self.handle_printer(req))
    }
}

fn query_info_error(request: DeviceIoRequest, status: NtStatus) -> Vec<SvcMessage> {
    vec![SvcMessage::from(
        RdpdrPdu::ClientDriveQueryInformationResponse(ClientDriveQueryInformationResponse {
            device_io_response: DeviceIoResponse::new(request, status),
            buffer: None,
        }),
    )]
}

fn query_dir_error(request: DeviceIoRequest, status: NtStatus) -> Vec<SvcMessage> {
    vec![SvcMessage::from(
        RdpdrPdu::ClientDriveQueryDirectoryResponse(ClientDriveQueryDirectoryResponse {
            device_io_reply: DeviceIoResponse::new(request, status),
            buffer: None,
        }),
    )]
}

fn lock_control_response(req: &ServerDriveLockControlRequest) -> Vec<SvcMessage> {
    let _ = req;
    vec![SvcMessage::from(RdpdrPdu::EmptyResponse)]
}

fn notify_change_response(req: &ServerDriveNotifyChangeDirectoryRequest) -> Vec<SvcMessage> {
    let _ = req;
    vec![SvcMessage::from(RdpdrPdu::EmptyResponse)]
}

fn new_file(path: &Path) -> Result<File, NtStatus> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| io_status(&error))
}

fn io_status(error: &io::Error) -> NtStatus {
    match error.kind() {
        io::ErrorKind::NotFound => NtStatus::NO_SUCH_FILE,
        io::ErrorKind::PermissionDenied => NtStatus::ACCESS_DENIED,
        io::ErrorKind::AlreadyExists => NtStatus::OBJECT_NAME_COLLISION,
        io::ErrorKind::NotADirectory => NtStatus::NOT_A_DIRECTORY,
        io::ErrorKind::DirectoryNotEmpty => NtStatus::DIRECTORY_NOT_EMPTY,
        _ => NtStatus::UNSUCCESSFUL,
    }
}

fn metadata_time(time: Option<SystemTime>) -> i64 {
    time.map_or(0, system_time_to_filetime)
}

fn system_time_to_filetime(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => {
            let ticks = i128::from(UNIX_EPOCH_FILETIME)
                + i128::from(duration.as_secs()) * 10_000_000
                + i128::from(duration.subsec_nanos() / 100);
            i64::try_from(ticks).unwrap_or(i64::MAX)
        }
        Err(error) => {
            let duration = error.duration();
            let ticks = i128::from(UNIX_EPOCH_FILETIME)
                - i128::from(duration.as_secs()) * 10_000_000
                - i128::from(duration.subsec_nanos() / 100);
            i64::try_from(ticks).unwrap_or(i64::MIN)
        }
    }
}

fn filetime_to_system_time(filetime: i64) -> Option<SystemTime> {
    if filetime <= 0 {
        return None;
    }
    let ticks = i128::from(filetime) - i128::from(UNIX_EPOCH_FILETIME);
    let nanos = ticks.checked_abs()?.checked_mul(100)?;
    let nanos = u64::try_from(nanos).ok()?;
    let duration = Duration::from_nanos(nanos);
    if ticks >= 0 {
        UNIX_EPOCH.checked_add(duration)
    } else {
        UNIX_EPOCH.checked_sub(duration)
    }
}

fn set_basic_information(path: &Path, info: &FileBasicInformation) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.read(true);
    if !path.is_dir() {
        options.write(true);
    }
    let file = options.open(path)?;
    let mut times = FileTimes::new();
    if let Some(time) = filetime_to_system_time(info.last_access_time) {
        times = times.set_accessed(time);
    }
    if let Some(time) = filetime_to_system_time(info.last_write_time) {
        times = times.set_modified(time);
    }
    file.set_times(times)?;
    drop(file);
    if info.file_attributes.is_empty() {
        Ok(())
    } else {
        set_readonly(
            path,
            info.file_attributes
                .contains(FileAttributes::FILE_ATTRIBUTE_READONLY),
        )
    }
}

#[cfg(unix)]
fn set_readonly(path: &Path, readonly: bool) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let metadata = fs::metadata(path)?;
    let mut mode = metadata.permissions().mode();
    if readonly {
        mode &= !0o222;
    } else {
        mode |= 0o200;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_readonly(path: &Path, readonly: bool) -> io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_readonly(readonly);
    fs::set_permissions(path, permissions)
}

fn file_attributes(metadata: &fs::Metadata, _name: &str) -> FileAttributes {
    let mut attributes = if metadata.is_dir() {
        FileAttributes::FILE_ATTRIBUTE_DIRECTORY
    } else {
        FileAttributes::FILE_ATTRIBUTE_ARCHIVE
    };
    if metadata.permissions().readonly() {
        attributes |= FileAttributes::FILE_ATTRIBUTE_READONLY;
    }
    attributes
}

/// Проверяет и нормализует путь, полученный от RDP-сервера.
fn sanitize_relative_path(raw: &str) -> Result<PathBuf, NtStatus> {
    sanitize_path(raw, false)
}

fn sanitize_path(raw: &str, allow_glob: bool) -> Result<PathBuf, NtStatus> {
    let raw = raw.trim_end_matches('\0').replace('\\', "/");
    if raw.contains('\0') {
        return Err(NtStatus::ACCESS_DENIED);
    }
    // Отсекаем формы вида \\?\C:\..., \\.\..., C:\...
    if raw.starts_with("//?/") || raw.starts_with("//./") {
        return Err(NtStatus::ACCESS_DENIED);
    }
    let mut path = PathBuf::new();
    for component in raw.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            return Err(NtStatus::ACCESS_DENIED);
        }
        if component.contains(':') {
            return Err(NtStatus::ACCESS_DENIED);
        }
        if !allow_glob && (component.contains('*') || component.contains('?')) {
            return Err(NtStatus::ACCESS_DENIED);
        }
        // На Windows PathBuf может трактовать такие компоненты как префикс.
        if cfg!(windows) && component.contains(['<', '>', '"', '|']) {
            return Err(NtStatus::ACCESS_DENIED);
        }
        path.push(component);
    }
    Ok(path)
}

fn has_glob(value: &str) -> bool {
    value.contains('*') || value.contains('?')
}

/// Простое сопоставление с шаблоном Windows: `*` и `?`, без учёта регистра.
fn glob_match(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    let name: Vec<char> = name.to_lowercase().chars().collect();
    let mut memo = vec![vec![None; name.len() + 1]; pattern.len() + 1];
    fn matches(
        pattern: &[char],
        name: &[char],
        pattern_index: usize,
        name_index: usize,
        memo: &mut [Vec<Option<bool>>],
    ) -> bool {
        if let Some(cached) = memo[pattern_index][name_index] {
            return cached;
        }
        let result = if pattern_index == pattern.len() {
            name_index == name.len()
        } else if pattern[pattern_index] == '*' {
            matches(pattern, name, pattern_index + 1, name_index, memo)
                || (name_index < name.len()
                    && matches(pattern, name, pattern_index, name_index + 1, memo))
        } else if name_index < name.len()
            && (pattern[pattern_index] == '?' || pattern[pattern_index] == name[name_index])
        {
            matches(pattern, name, pattern_index + 1, name_index + 1, memo)
        } else {
            false
        };
        memo[pattern_index][name_index] = Some(result);
        result
    }
    matches(&pattern, &name, 0, 0, &mut memo)
}

fn valid_print_destination(destination: &str) -> bool {
    !destination.is_empty()
        && destination.len() <= 128
        && !destination.starts_with('-')
        && !destination
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
}

fn discover_local_printer() -> Option<LocalPrinter> {
    let destination = match std::env::var("REMOTIX_PRINTER") {
        Ok(raw) => {
            let destination = raw.trim();
            if destination.is_empty() {
                None
            } else if valid_print_destination(destination) {
                Some(destination.to_string())
            } else {
                logging::rdp_warn(
                    "RDPDR: REMOTIX_PRINTER содержит недопустимое имя очереди; \
                     используется принтер CUPS по умолчанию",
                );
                None
            }
        }
        Err(_) => None,
    };
    for (program, tool) in [("lp", PrintTool::Lp), ("lpr", PrintTool::Lpr)] {
        if let Some(program) = find_in_path(program) {
            return Some(LocalPrinter {
                program,
                tool,
                destination,
                timeout: PRINT_SUBMIT_TIMEOUT,
            });
        }
    }
    None
}

fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|directory| !directory.as_os_str().is_empty())
        .map(|directory| directory.join(program))
        .find(|candidate| is_executable_file(candidate))
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn submit_print_job(printer: &LocalPrinter, job_path: &Path) -> Result<(), String> {
    let (stderr_stdio, stderr_path) = stderr_capture(job_path);
    let mut command = printer.command(job_path);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_stdio);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            if let Some(path) = stderr_path {
                let _ = fs::remove_file(path);
            }
            return Err(format!(
                "не удалось запустить {}: {error}",
                printer.tool.name()
            ));
        }
    };
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if started.elapsed() >= printer.timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(format!(
                        "{} не завершился за {} мс",
                        printer.tool.name(),
                        printer.timeout.as_millis()
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!(
                    "ошибка ожидания завершения {}: {error}",
                    printer.tool.name()
                ));
            }
        }
    };
    let stderr = stderr_path.as_deref().and_then(read_stderr_summary);
    if let Some(path) = stderr_path {
        let _ = fs::remove_file(path);
    }
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => {
            let reason = match status.code() {
                Some(code) => format!("код {code}"),
                None => "завершение по сигналу".to_string(),
            };
            match stderr {
                Some(detail) => Err(format!(
                    "{} завершился ({reason}): {detail}",
                    printer.tool.name()
                )),
                None => Err(format!("{} завершился ({reason})", printer.tool.name())),
            }
        }
        Err(error) => match stderr {
            Some(detail) => Err(format!("{error}: {detail}")),
            None => Err(error),
        },
    }
}

fn stderr_capture(job_path: &Path) -> (Stdio, Option<PathBuf>) {
    let Some(file_name) = job_path.file_name() else {
        return (Stdio::null(), None);
    };
    let mut stderr_name = file_name.to_os_string();
    stderr_name.push(".stderr");
    let path = job_path.with_file_name(stderr_name);
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(file) => (Stdio::from(file), Some(path)),
        Err(_) => (Stdio::null(), None),
    }
}

fn read_stderr_summary(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?.take(PRINT_STDERR_LIMIT);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.chars().take(300).collect())
    }
}

fn print_job_name(raw: &str, file_id: u32) -> String {
    let normalized = raw.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("print-job");
    let mut safe = String::new();
    for character in base.chars() {
        if character.is_alphanumeric() || matches!(character, '.' | '-' | '_' | ' ') {
            safe.push(character);
        } else {
            safe.push('_');
        }
    }
    let safe = safe.trim_matches(|character: char| character == '.' || character == ' ');
    let safe = if safe.is_empty() { "print-job" } else { safe };
    let safe = safe.strip_suffix(".ps").unwrap_or(safe);
    let safe: String = safe.chars().take(80).collect();
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    format!("{timestamp}-{file_id}-{safe}.ps")
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "remotix-rdpdr-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn u32_at(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(
            bytes
                .get(offset..offset + 4)
                .expect("поле u32 в ответе RDPDR")
                .try_into()
                .expect("размер поля u32"),
        )
    }

    fn i64_at(bytes: &[u8], offset: usize) -> i64 {
        i64::from_le_bytes(
            bytes
                .get(offset..offset + 8)
                .expect("поле i64 в ответе RDPDR")
                .try_into()
                .expect("размер поля i64"),
        )
    }

    /// Разбирает общий заголовок и `DeviceIoResponse` клиентского ответа.
    ///
    /// `RdpdrPdu::decode` поддерживает только серверные PDU, поэтому ответы
    /// проверяются по реальному потоку байт: заголовок (4), DeviceId (4),
    /// CompletionId (4), IoStatus (4), затем тело конкретного ответа.
    fn completion(message: &SvcMessage) -> (NtStatus, Vec<u8>) {
        let bytes = message.encode_unframed_pdu().expect("кодирование RDPDR");
        assert!(bytes.len() >= 16, "ответ короче DeviceIoResponse");
        assert_eq!(u16::from_le_bytes([bytes[0], bytes[1]]), 0x4472);
        assert_eq!(u16::from_le_bytes([bytes[2], bytes[3]]), 0x4943);
        (NtStatus::from(u32_at(&bytes, 12)), bytes[16..].to_vec())
    }

    /// Тело ответа с 32-битным префиксом длины.
    fn payload(body: &[u8]) -> &[u8] {
        let length = usize::try_from(u32_at(body, 0)).expect("длина буфера");
        body.get(4..4 + length).expect("буфер ответа RDPDR")
    }

    fn io_request(file_id: u32, completion_id: u32) -> DeviceIoRequest {
        DeviceIoRequest {
            device_id: DRIVE_DEVICE_ID,
            file_id,
            completion_id,
            major_function: ironrdp_rdpdr::pdu::efs::MajorFunction::Create,
            minor_function: 0u32.into(),
        }
    }

    fn create_request(path: &str) -> DeviceCreateRequest {
        DeviceCreateRequest {
            device_io_request: io_request(0, 1),
            desired_access: DesiredAccess::FILE_READ_DATA_OR_FILE_LIST_DIRECTORY
                | DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE,
            allocation_size: 0,
            file_attributes: FileAttributes::empty(),
            shared_access: ironrdp_rdpdr::pdu::efs::SharedAccess::empty(),
            create_disposition: CreateDisposition::FILE_OPEN_IF,
            create_options: CreateOptions::empty(),
            path: path.to_string(),
        }
    }

    fn printer_create_request(path: &str) -> DeviceCreateRequest {
        let mut request = create_request(path);
        request.device_io_request.device_id = PRINTER_DEVICE_ID;
        request
    }

    #[test]
    fn rejects_path_traversal_and_absolute_paths() {
        assert!(sanitize_relative_path("..").is_err());
        assert!(sanitize_relative_path("a/../../b").is_err());
        assert!(sanitize_relative_path("C:/Windows").is_err());
        assert!(sanitize_relative_path("//?/C:/Windows").is_err());
        assert_eq!(
            sanitize_relative_path("\\Docs\\file.txt").unwrap(),
            PathBuf::from("Docs/file.txt")
        );
    }

    #[test]
    fn windows_glob_matches_case_insensitively() {
        assert!(glob_match("*.TXT", "report.txt"));
        assert!(glob_match("file?.log", "FILE1.LOG"));
        assert!(!glob_match("*.txt", "report.log"));
    }

    #[test]
    fn drive_create_write_read_close() {
        let root = temp_dir("drive");
        let spool = root.join("spool");
        fs::create_dir_all(root.join("docs")).unwrap();
        let mut backend = FileRedirectionBackend::new(root.clone(), spool).unwrap();
        let created = backend.create_drive(create_request("docs/note.txt"));
        let (status, body) = completion(&created[0]);
        assert_eq!(status, NtStatus::SUCCESS);
        let file_id = u32_at(&body, 0);
        assert_ne!(file_id, 0);

        let write = DeviceWriteRequest {
            device_io_request: io_request(file_id, 2),
            offset: 0,
            write_data: b"hello".to_vec(),
        };
        let (status, body) = completion(&backend.write_drive(write)[0]);
        assert_eq!(status, NtStatus::SUCCESS);
        assert_eq!(u32_at(&body, 0), 5);
        assert_eq!(fs::read(root.join("docs/note.txt")).unwrap(), b"hello");

        let read = DeviceReadRequest {
            device_io_request: io_request(file_id, 3),
            length: 5,
            offset: 0,
        };
        let (status, body) = completion(&backend.read_drive(read)[0]);
        assert_eq!(status, NtStatus::SUCCESS);
        assert_eq!(payload(&body), b"hello");

        let query = ServerDriveQueryInformationRequest {
            device_io_request: io_request(file_id, 4),
            file_info_class_lvl: FileInformationClassLevel::FILE_STANDARD_INFORMATION,
        };
        let (status, body) = completion(&backend.query_information(query)[0]);
        assert_eq!(status, NtStatus::SUCCESS);
        let info = payload(&body);
        assert_eq!(i64_at(info, 0), 4096);
        assert_eq!(i64_at(info, 8), 5);

        let close = DeviceCloseRequest {
            device_io_request: io_request(file_id, 5),
        };
        let (status, _) = completion(&backend.close_drive(close)[0]);
        assert_eq!(status, NtStatus::SUCCESS);
        assert!(backend.drives.is_empty());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn query_volume_reports_capacity() {
        let root = temp_dir("volume");
        let spool = root.join("spool");
        let backend = FileRedirectionBackend::new(root.clone(), spool).unwrap();
        let query = ServerDriveQueryVolumeInformationRequest {
            device_io_request: io_request(1, 6),
            fs_info_class_lvl: FileSystemInformationClassLevel::FILE_FS_SIZE_INFORMATION,
        };
        let (status, body) = completion(&backend.query_volume(query)[0]);
        assert_eq!(status, NtStatus::SUCCESS);
        let size = payload(&body);
        assert_eq!(i64_at(size, 0), 268_435_456);
        assert_eq!(i64_at(size, 8), 134_217_728);
        assert_eq!(u32_at(size, 16), 8);
        assert_eq!(u32_at(size, 20), 512);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn directory_listing_is_root_relative_and_reports_end() {
        let root = temp_dir("dir");
        let spool = root.join("spool");
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/a.txt"), b"a").unwrap();
        fs::write(root.join("docs/b.log"), b"b").unwrap();
        let mut backend = FileRedirectionBackend::new(root.clone(), spool).unwrap();
        let created = backend.create_drive(create_request("docs"));
        let (status, body) = completion(&created[0]);
        assert_eq!(status, NtStatus::SUCCESS);
        let file_id = u32_at(&body, 0);
        let query = ServerDriveQueryDirectoryRequest {
            device_io_request: io_request(file_id, 7),
            file_info_class_lvl: FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
            initial_query: 1,
            path: "docs\\*.txt".to_string(),
        };
        let (status, body) = completion(&backend.query_directory(query)[0]);
        assert_eq!(status, NtStatus::SUCCESS);
        assert!(u32_at(&body, 0) > 0);
        assert_eq!(
            backend
                .drives
                .get(&file_id)
                .unwrap()
                .dir_entries
                .as_ref()
                .unwrap()
                .len(),
            1
        );

        let next = ServerDriveQueryDirectoryRequest {
            device_io_request: io_request(file_id, 8),
            file_info_class_lvl: FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
            initial_query: 0,
            path: String::new(),
        };
        let (status, body) = completion(&backend.query_directory(next)[0]);
        assert_eq!(status, NtStatus::NO_MORE_FILES);
        assert_eq!(u32_at(&body, 0), 0);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_rejected() {
        let root = temp_dir("symlink-root");
        let outside = temp_dir("symlink-outside");
        fs::write(outside.join("secret.txt"), b"secret").unwrap();
        symlink(&outside, root.join("escape")).unwrap();
        let spool = root.join("spool");
        let mut backend = FileRedirectionBackend::new(root.clone(), spool).unwrap();
        let created = backend.create_drive(create_request("escape/secret.txt"));
        let (status, body) = completion(&created[0]);
        assert_eq!(status, NtStatus::ACCESS_DENIED);
        assert_eq!(u32_at(&body, 0), 0);

        let created_dir = backend.create_drive(create_request("."));
        let (status, body) = completion(&created_dir[0]);
        assert_eq!(status, NtStatus::SUCCESS);
        let dir_id = u32_at(&body, 0);
        let query = ServerDriveQueryDirectoryRequest {
            device_io_request: io_request(dir_id, 9),
            file_info_class_lvl: FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION,
            initial_query: 1,
            path: "esc*".to_string(),
        };
        let (status, _) = completion(&backend.query_directory(query)[0]);
        assert_eq!(status, NtStatus::NO_MORE_FILES);
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }

    #[test]
    fn printer_without_cups_retains_postscript_in_spool() {
        let root = temp_dir("printer");
        let spool = root.join("spool");
        let mut backend =
            FileRedirectionBackend::new_with_printer(root.clone(), spool.clone(), None).unwrap();
        let create = PrinterIoRequest::Create(printer_create_request("report.doc"));
        let messages = backend.handle_printer_io_request(create).unwrap();
        let (status, body) = completion(&messages[0]);
        assert_eq!(status, NtStatus::SUCCESS);
        let file_id = u32_at(&body, 0);
        let write = DeviceWriteRequest {
            device_io_request: DeviceIoRequest {
                device_id: PRINTER_DEVICE_ID,
                ..io_request(file_id, 10)
            },
            offset: 0,
            write_data: b"%!PS-Adobe-3.0\n".to_vec(),
        };
        let (status, body) = completion(
            &backend
                .handle_printer_io_request(PrinterIoRequest::Write(write))
                .unwrap()[0],
        );
        assert_eq!(status, NtStatus::SUCCESS);
        assert_eq!(u32_at(&body, 0), 15);
        let close = DeviceCloseRequest {
            device_io_request: DeviceIoRequest {
                device_id: PRINTER_DEVICE_ID,
                ..io_request(file_id, 11)
            },
        };
        let (status, _) = completion(
            &backend
                .handle_printer_io_request(PrinterIoRequest::Close(close))
                .unwrap()[0],
        );
        assert_eq!(status, NtStatus::SUCCESS);
        let jobs: Vec<_> = fs::read_dir(&spool)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].to_string_lossy().ends_with(".ps"));
        assert_eq!(fs::read(&jobs[0]).unwrap(), b"%!PS-Adobe-3.0\n");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn printer_job_size_is_bounded() {
        let root = temp_dir("printer-limit");
        let spool = root.join("spool");
        let mut backend =
            FileRedirectionBackend::new_with_printer(root.clone(), spool.clone(), None).unwrap();
        let create = PrinterIoRequest::Create(printer_create_request("huge.doc"));
        let messages = backend.handle_printer_io_request(create).unwrap();
        let (status, body) = completion(&messages[0]);
        assert_eq!(status, NtStatus::SUCCESS);
        let file_id = u32_at(&body, 0);
        let write = DeviceWriteRequest {
            device_io_request: DeviceIoRequest {
                device_id: PRINTER_DEVICE_ID,
                ..io_request(file_id, 12)
            },
            offset: MAX_PRINT_JOB,
            write_data: b"x".to_vec(),
        };
        let (status, body) = completion(
            &backend
                .handle_printer_io_request(PrinterIoRequest::Write(write))
                .unwrap()[0],
        );
        assert_eq!(status, NtStatus::UNSUCCESSFUL);
        assert_eq!(u32_at(&body, 0), 0);
        let close = DeviceCloseRequest {
            device_io_request: DeviceIoRequest {
                device_id: PRINTER_DEVICE_ID,
                ..io_request(file_id, 13)
            },
        };
        let (status, _) = completion(
            &backend
                .handle_printer_io_request(PrinterIoRequest::Close(close))
                .unwrap()[0],
        );
        assert_eq!(status, NtStatus::UNSUCCESSFUL);
        let _ = fs::remove_dir_all(root);
    }

    fn submit_postscript(
        backend: &mut FileRedirectionBackend,
        name: &str,
        document: &[u8],
    ) -> NtStatus {
        let create = PrinterIoRequest::Create(printer_create_request(name));
        let messages = backend.handle_printer_io_request(create).unwrap();
        let (status, body) = completion(&messages[0]);
        assert_eq!(status, NtStatus::SUCCESS);
        let file_id = u32_at(&body, 0);
        let write = DeviceWriteRequest {
            device_io_request: DeviceIoRequest {
                device_id: PRINTER_DEVICE_ID,
                ..io_request(file_id, 20)
            },
            offset: 0,
            write_data: document.to_vec(),
        };
        let (status, _) = completion(
            &backend
                .handle_printer_io_request(PrinterIoRequest::Write(write))
                .unwrap()[0],
        );
        assert_eq!(status, NtStatus::SUCCESS);
        let close = DeviceCloseRequest {
            device_io_request: DeviceIoRequest {
                device_id: PRINTER_DEVICE_ID,
                ..io_request(file_id, 21)
            },
        };
        let (status, _) = completion(
            &backend
                .handle_printer_io_request(PrinterIoRequest::Close(close))
                .unwrap()[0],
        );
        status
    }

    fn spool_files(spool: &Path) -> Vec<PathBuf> {
        fs::read_dir(spool)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    #[test]
    fn print_command_builds_safe_argv() {
        let lp = LocalPrinter {
            program: PathBuf::from("lp"),
            tool: PrintTool::Lp,
            destination: Some("Office_Queue".to_string()),
            timeout: PRINT_SUBMIT_TIMEOUT,
        };
        let args: Vec<String> = lp
            .command(Path::new("/tmp/job.ps"))
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["-d", "Office_Queue", "/tmp/job.ps"]);

        let lpr = LocalPrinter {
            program: PathBuf::from("lpr"),
            tool: PrintTool::Lpr,
            destination: Some("Office_Queue".to_string()),
            timeout: PRINT_SUBMIT_TIMEOUT,
        };
        let args: Vec<String> = lpr
            .command(Path::new("/tmp/job.ps"))
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["-P", "Office_Queue", "/tmp/job.ps"]);

        assert!(valid_print_destination("Office_Queue"));
        assert!(valid_print_destination("printer@cups.local"));
        assert!(!valid_print_destination(""));
        assert!(!valid_print_destination("-d"));
        assert!(!valid_print_destination("bad queue"));
        assert!(!valid_print_destination("queue\nname"));
    }

    #[cfg(unix)]
    fn shell_quote(path: &Path) -> String {
        format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
    }

    #[cfg(unix)]
    fn fake_printer_script(directory: &Path, name: &str, body: &str) -> PathBuf {
        let path = directory.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn printer_submits_job_to_fake_lp_and_cleans_spool() {
        let root = temp_dir("printer-lp");
        let spool = root.join("spool");
        let args_log = root.join("lp-args.txt");
        let body_log = root.join("lp-body.ps");
        let script_body = format!(
            "printf '%s\\n' \"$@\" > {}\nfor last; do :; done\ncat \"$last\" > {}\n",
            shell_quote(&args_log),
            shell_quote(&body_log)
        );
        let script = fake_printer_script(&root, "fake-lp", &script_body);
        let printer = LocalPrinter {
            program: script,
            tool: PrintTool::Lp,
            destination: Some("REMOTE_QUEUE".to_string()),
            timeout: Duration::from_secs(2),
        };
        let mut backend =
            FileRedirectionBackend::new_with_printer(root.clone(), spool.clone(), Some(printer))
                .unwrap();
        let document = b"%!PS-Adobe-3.0\n%%Pages: 1\n";
        let status = submit_postscript(&mut backend, "report.doc", document);
        assert_eq!(status, NtStatus::SUCCESS);

        let args: Vec<String> = fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(args.len(), 3, "{args:?}");
        assert_eq!(args[0], "-d");
        assert_eq!(args[1], "REMOTE_QUEUE");
        assert!(args[2].ends_with(".ps"), "{args:?}");
        assert_eq!(fs::read(&body_log).unwrap(), document);
        assert!(spool_files(&spool).is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn printer_submission_failure_keeps_job_and_reports_stderr() {
        let root = temp_dir("printer-lp-fail");
        let spool = root.join("spool");
        let script = fake_printer_script(
            &root,
            "fake-lp-fail",
            "echo 'lp: Error - no default destination available.' >&2\nexit 7\n",
        );
        let printer = LocalPrinter {
            program: script,
            tool: PrintTool::Lp,
            destination: None,
            timeout: Duration::from_secs(2),
        };
        let mut backend =
            FileRedirectionBackend::new_with_printer(root.clone(), spool.clone(), Some(printer))
                .unwrap();
        let document = b"%!PS-Adobe-3.0\nshowpage\n";
        let status = submit_postscript(&mut backend, "report.ps", document);
        assert_eq!(status, NtStatus::UNSUCCESSFUL);

        let files = spool_files(&spool);
        assert_eq!(files.len(), 1, "{files:?}");
        assert!(files[0].to_string_lossy().ends_with(".ps"));
        assert_eq!(fs::read(&files[0]).unwrap(), document);

        let error = submit_print_job(backend.printer.as_ref().unwrap(), &files[0]).unwrap_err();
        assert!(error.contains("код 7"), "{error}");
        assert!(error.contains("no default destination"), "{error}");
        assert_eq!(spool_files(&spool), [files[0].clone()]);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn printer_submission_timeout_is_bounded_and_keeps_job() {
        let root = temp_dir("printer-lp-timeout");
        let spool = root.join("spool");
        let script = fake_printer_script(&root, "fake-lp-slow", "exec sleep 10\n");
        let printer = LocalPrinter {
            program: script,
            tool: PrintTool::Lp,
            destination: None,
            timeout: Duration::from_millis(150),
        };
        let mut backend =
            FileRedirectionBackend::new_with_printer(root.clone(), spool.clone(), Some(printer))
                .unwrap();
        let document = b"%!PS-Adobe-3.0\ntimeout\n";
        let started = Instant::now();
        let status = submit_postscript(&mut backend, "slow.ps", document);
        assert_eq!(status, NtStatus::UNSUCCESSFUL);
        assert!(started.elapsed() < Duration::from_secs(3));

        let files = spool_files(&spool);
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(fs::read(&files[0]).unwrap(), document);
        let _ = fs::remove_dir_all(root);
    }
}

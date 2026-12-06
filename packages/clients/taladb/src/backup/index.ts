// `taladb/backup`: optional transport for encrypted TDBK backup artifacts.
// PROVISIONAL until v0.14.0 M4. Imports nothing from the database client, so
// importing it never loads the engine. See docs/guide/backup-transport.md.

export {
  BackupTransportError,
  createBackupObjectKey,
  type BackupDownload,
  type BackupDownloadOptions,
  type BackupListOptions,
  type BackupObject,
  type BackupTransport,
  type BackupTransportErrorCode,
  type BackupUploadOptions,
  type BackupUploadResult,
  type BackupUploadSource,
  type ReplayableBackupSource,
} from './transport';
export {
  createPresignedHttpTransport,
  type PresignContext,
  type PresignedHttpRetryOptions,
  type PresignedHttpTransportOptions,
  type PresignedRequest,
} from './presigned-http';

export interface RemoteFileUploadItem {
  file: File;
  relativePath: string;
}

interface FileSystemEntryLike {
  isDirectory: boolean;
  isFile: boolean;
  name: string;
}

interface FileSystemFileEntryLike extends FileSystemEntryLike {
  file: (success: (file: File) => void, error?: (error: DOMException) => void) => void;
}

interface FileSystemDirectoryReaderLike {
  readEntries: (
    success: (entries: FileSystemEntryLike[]) => void,
    error?: (error: DOMException) => void,
  ) => void;
}

interface FileSystemDirectoryEntryLike extends FileSystemEntryLike {
  createReader: () => FileSystemDirectoryReaderLike;
}

interface DataTransferItemWithEntry {
  webkitGetAsEntry?: () => FileSystemEntryLike | null;
}

export async function extractUploadItems(dataTransfer: DataTransfer): Promise<RemoteFileUploadItem[]> {
  const items = Array.from(dataTransfer.items || []);
  if (items.length > 0) {
    const collected = await Promise.all(
      items
        .filter((item) => item.kind === "file")
        .map(async (item) => {
          const entry = (item as unknown as DataTransferItemWithEntry).webkitGetAsEntry?.();
          if (entry) {
            return collectEntryUploadItems(entry, "");
          }
          const file = item.getAsFile();
          return file ? [{ file, relativePath: file.name }] : [];
        }),
    );
    return collected.flat();
  }

  return Array.from(dataTransfer.files || []).map((file) => ({
    file,
    relativePath: relativePathForFile(file),
  }));
}

async function collectEntryUploadItems(
  entry: FileSystemEntryLike,
  prefix: string,
): Promise<RemoteFileUploadItem[]> {
  if (entry.isFile) {
    const file = await readFileEntry(entry as FileSystemFileEntryLike);
    return [{ file, relativePath: `${prefix}${file.name}` }];
  }

  if (!entry.isDirectory) {
    return [];
  }

  const directory = entry as FileSystemDirectoryEntryLike;
  const entries = await readAllDirectoryEntries(directory);
  const nextPrefix = `${prefix}${directory.name}/`;
  const nested = await Promise.all(entries.map((item) => collectEntryUploadItems(item, nextPrefix)));
  return nested.flat();
}

function readFileEntry(entry: FileSystemFileEntryLike) {
  return new Promise<File>((resolve, reject) => {
    entry.file(resolve, reject);
  });
}

function readAllDirectoryEntries(entry: FileSystemDirectoryEntryLike) {
  const reader = entry.createReader();
  const entries: FileSystemEntryLike[] = [];

  return new Promise<FileSystemEntryLike[]>((resolve, reject) => {
    function readNextBatch() {
      reader.readEntries((batch) => {
        if (batch.length === 0) {
          resolve(entries);
          return;
        }
        entries.push(...batch);
        readNextBatch();
      }, reject);
    }

    readNextBatch();
  });
}

function relativePathForFile(file: File) {
  const withRelativePath = file as File & { webkitRelativePath?: string };
  return withRelativePath.webkitRelativePath || file.name;
}

export function hasLocalFileDrop(dataTransfer: DataTransfer) {
  const types = Array.from(dataTransfer.types || []).map((type) => type.toLowerCase());
  if (types.includes("files")) {
    return true;
  }
  if (Array.from(dataTransfer.items || []).some((item) => item.kind === "file")) {
    return true;
  }
  return (dataTransfer.files?.length || 0) > 0;
}

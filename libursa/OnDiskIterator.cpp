#include "OnDiskIterator.h"

#include <fstream>
#include <sstream>

#include "Json.h"
#include "Utils.h"
#include "spdlog/spdlog.h"

OnDiskIterator::OnDiskIterator(const DatabaseName &name,
                               const DatabaseName &datafile_name,
                               uint64_t total_files, uint64_t byte_offset,
                               uint64_t file_offset, std::time_t last_read_time,
                               std::vector<std::string> quarantined)
    : name(name),
      datafile_name(datafile_name),
      total_files(total_files),
      byte_offset(byte_offset),
      file_offset(file_offset),
      last_read_time(last_read_time),
      quarantined(std::make_shared<const std::vector<std::string>>(
          std::move(quarantined))) {}

void write_itermeta(const DatabaseName &target, uint64_t byte_offset,
                    uint64_t file_offset, uint64_t total_files,
                    const DatabaseName &backing_storage,
                    const std::vector<std::string> &quarantined) {
    json iter_json;
    iter_json["byte_offset"] = byte_offset;
    iter_json["file_offset"] = file_offset;
    iter_json["total_files"] = total_files;
    iter_json["backing_storage"] = backing_storage.get_filename();
    iter_json["last_read_timestamp"] = std::time(nullptr);
    iter_json["quarantined_datasets"] = quarantined;

    std::stringstream out;
    out << std::setw(4) << iter_json << '\n';
    write_file_atomically(target.get_full_path(), out.str());
}

void OnDiskIterator::save() {
    write_itermeta(name, byte_offset, file_offset, total_files, datafile_name,
                   *quarantined);
    spdlog::info("SAVE: {}", name.get_filename());
}

void OnDiskIterator::drop() {
    fs::remove(name.get_full_path());
    fs::remove(datafile_name.get_full_path());
}

OnDiskIterator OnDiskIterator::load(const DatabaseName &name) {
    std::ifstream in(name.get_full_path(), std::ifstream::binary);
    json j;
    in >> j;

    uint64_t byte_offset = j["byte_offset"];
    uint64_t file_offset = j["file_offset"];
    uint64_t total_files = j["total_files"];
    auto datafile_name = name.derive("iterator", j["backing_storage"]);
    uint64_t last_read_timestamp = j["last_read_timestamp"];
    // Metadata written by older versions has no such key: nothing was recorded.
    std::vector<std::string> quarantined =
        j.value("quarantined_datasets", std::vector<std::string>{});

    return OnDiskIterator(name, datafile_name, total_files, byte_offset,
                          file_offset, last_read_timestamp,
                          std::move(quarantined));
}

void OnDiskIterator::pop(uint64_t count, std::vector<std::string> *out) {
    // Every name in the data file is terminated by a newline, and the data
    // file holds exactly total_files names. Anything else means the file was
    // truncated, deleted or never fully written: fail loudly instead of
    // returning fewer (or empty) names, which callers read as "done".
    std::ifstream reader(datafile_name.get_full_path(), std::ios_base::binary);
    if (!reader) {
        throw std::runtime_error("iterator data file is missing: " +
                                 datafile_name.get_filename());
    }
    reader.seekg(byte_offset);
    if (!reader) {
        throw std::runtime_error("iterator data file is truncated");
    }

    for (uint64_t i = 0; i < count && file_offset < total_files; i++) {
        std::string next;
        std::getline(reader, next);
        if (reader.fail() || reader.eof() || next.empty()) {
            // eof() after getline means the last name had no newline,
            // i.e. a torn write; fail() means no data at all.
            throw std::runtime_error("iterator data file is truncated");
        }
        out->emplace_back(next);
        file_offset += 1;
    }

    auto pos = reader.tellg();
    if (pos < 0) {
        throw std::runtime_error("iterator data file read failed");
    }
    byte_offset = static_cast<uint64_t>(pos);
}

void OnDiskIterator::construct(const DatabaseName &location,
                               const DatabaseName &backing_storage,
                               uint64_t total_files,
                               const std::vector<std::string> &quarantined) {
    fsync_path(backing_storage.get_full_path());
    write_itermeta(location, 0, 0, total_files, backing_storage, quarantined);
}

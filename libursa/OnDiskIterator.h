#pragma once

#include <ctime>
#include <memory>
#include <string>
#include <vector>

#include "DatabaseName.h"

class OnDiskIterator {
    DatabaseName name;
    DatabaseName datafile_name;
    uint64_t total_files;
    uint64_t byte_offset;
    uint64_t file_offset;
    std::time_t last_read_time;
    // Datasets that were quarantined (and so skipped) when the iterator was
    // created. Stored with the iterator, so a pop still reports what it missed
    // after a restart that repaired the datasets.
    // Shared and immutable: snapshots copy iterators, and the list can be long.
    std::shared_ptr<const std::vector<std::string>> quarantined;

    OnDiskIterator(const DatabaseName &name, const DatabaseName &datafile_name,
                   uint64_t total_files, uint64_t byte_offset,
                   uint64_t file_offset, std::time_t last_read_time,
                   std::vector<std::string> quarantined);

   public:
    const DatabaseName &get_name() const { return name; }
    const DatabaseName &get_data_name() const { return datafile_name; }

    void pop(uint64_t count, std::vector<std::string> *out);
    void save();
    void drop();

    uint64_t get_byte_offset() const { return byte_offset; }
    uint64_t get_file_offset() const { return file_offset; }
    uint64_t get_total_files() const { return total_files; }
    std::time_t get_last_read_time() const { return last_read_time; }
    const std::vector<std::string> &get_quarantined() const {
        return *quarantined;
    }

    void update_offset(uint64_t new_bytes, uint64_t new_files) {
        byte_offset = new_bytes;
        file_offset = new_files;
        // An iterator that is being read is not stale: refresh the in-memory
        // timestamp so the garbage collector never drops it while in use.
        last_read_time = std::time(nullptr);
    }

    static OnDiskIterator load(const DatabaseName &name);

    static void construct(const DatabaseName &location,
                          const DatabaseName &backing_storage,
                          uint64_t total_files,
                          const std::vector<std::string> &quarantined = {});
};

#pragma once

#include <experimental/filesystem>
#include <map>
#include <set>
#include <string>
#include <unordered_map>
#include <vector>

#include "DatabaseConfig.h"
#include "DatabaseSnapshot.h"
#include "OnDiskDataset.h"
#include "OnDiskIterator.h"
#include "Task.h"

// Holds an exclusive flock() on "<db file>.lock" for as long as it lives, so
// only one process (daemon, ursadb_index, ursadb_compact, ursadb_trim) can
// open a database at a time. Two processes writing the same database
// overwrite each other's metadata and can delete each other's files.
class DatabaseFileLock {
    int fd_ = -1;

   public:
    explicit DatabaseFileLock(const fs::path &db_file);
    DatabaseFileLock(const DatabaseFileLock &) = delete;
    DatabaseFileLock &operator=(const DatabaseFileLock &) = delete;
    DatabaseFileLock(DatabaseFileLock &&other) noexcept : fd_(other.fd_) {
        other.fd_ = -1;
    }
    ~DatabaseFileLock();
};

class Database {
    DatabaseFileLock file_lock_;
    fs::path db_name;
    fs::path db_base;
    std::map<std::string, OnDiskIterator> iterators;
    std::vector<OnDiskDataset *> working_datasets;
    std::vector<std::unique_ptr<OnDiskDataset>> loaded_datasets;
    std::vector<std::string> quarantined_datasets;
    DatabaseConfig config_;

    uint64_t last_task_id;
    std::unordered_map<uint64_t, std::unique_ptr<TaskSpec>> tasks;

    uint64_t allocate_task_id();
    void load_from_disk();

    explicit Database(const std::string &fname, bool initialize);

    bool can_acquire(const DatabaseLock &newlock) const;

    // Find and remove all stale iterators from disk.
    // Iterators older than iterator_gc_seconds are removed.
    // This may cause database to be saved.
    void collect_stale_iterators();

   public:
    explicit Database(const std::string &fname);

    const fs::path &get_name() const { return db_name; };
    const fs::path &get_base() const { return db_base; };
    const std::unordered_map<uint64_t, std::unique_ptr<TaskSpec>> &
    current_tasks() {
        return tasks;
    }
    void commit_task(const TaskSpec &spec,
                     const std::vector<DBChange> &changes);
    const TaskSpec &get_task(uint64_t task_id);
    void erase_task(uint64_t task_id);
    TaskSpec *allocate_task();
    TaskSpec *allocate_task(const std::string &request,
                            const std::string &conn_id,
                            const std::vector<DatabaseLock> &locks);

    const std::vector<OnDiskDataset *> &working_sets() const {
        return working_datasets;
    }
    const std::vector<std::unique_ptr<OnDiskDataset>> &loaded_sets() const {
        return loaded_datasets;
    }
    bool has_quarantined_datasets() const {
        return !quarantined_datasets.empty();
    }

    const std::map<std::string, OnDiskIterator> &get_iterators() const {
        return iterators;
    }

    static void create(const std::string &fname);
    void load_iterator(const DatabaseName &name);
    // Updates the in-memory iterator. Files of drained iterators are added to
    // to_drop, and iterators whose metadata must be written to to_save.
    void update_iterator(const DatabaseName &name, uint64_t byte_offset,
                         uint64_t file_offset,
                         std::vector<OnDiskIterator> *to_drop,
                         std::set<std::string> *to_save);
    void load_dataset(const std::string &ds);
    OnDiskDataset *find_working_dataset(const std::string &name);
    void drop_dataset(const std::string &dsname);
    void destroy_dataset(const std::string &dsname);
    void collect_garbage(std::set<DatabaseSnapshot *> &working_snapshots);
    DatabaseSnapshot snapshot();
    void save();
    const DatabaseConfig &config() { return config_; }
};

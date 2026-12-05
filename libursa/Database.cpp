#include "Database.h"

#include <fcntl.h>
#include <sys/file.h>
#include <unistd.h>

#include <experimental/filesystem>
#include <fstream>
#include <memory>
#include <sstream>
#include <stdexcept>
#include <system_error>

#include "Core.h"
#include "ExclusiveFile.h"
#include "Json.h"
#include "Version.h"
#include "spdlog/spdlog.h"

DatabaseFileLock::DatabaseFileLock(const fs::path &db_file) {
    fs::path lock_path = db_file;
    lock_path += ".lock";
    fd_ = ::open(lock_path.c_str(), O_RDWR | O_CREAT | O_CLOEXEC, 0600);
    if (fd_ < 0) {
        throw std::runtime_error("can't open lock file " + lock_path.string());
    }
    if (::flock(fd_, LOCK_EX | LOCK_NB) != 0) {
        ::close(fd_);
        fd_ = -1;
        throw std::runtime_error(
            "database is already open in another process (" +
            lock_path.string() + " is locked)");
    }
}

DatabaseFileLock::~DatabaseFileLock() {
    if (fd_ >= 0) {
        ::close(fd_);
    }
}

Database::Database(const std::string &fname, bool initialize)
    : file_lock_(fs::absolute(fname)), last_task_id(0) {
    fs::path fpath = fs::absolute(fname);
    db_name = fs::path(fpath).filename();
    db_base = fs::path(fpath).parent_path();

    if (initialize) {
        load_from_disk();
    }
}

Database::Database(const std::string &fname) : Database(fname, true) {}

OnDiskDataset *Database::find_working_dataset(const std::string &name) {
    for (auto ds : working_datasets) {
        if (ds->get_id() == name) {
            return ds;
        }
    }
    return nullptr;
}

void Database::load_from_disk() {
    std::ifstream db_file(db_base / db_name, std::ifstream::binary);

    if (db_file.fail()) {
        throw std::runtime_error("Failed to open database file");
    }

    json db_json;

    try {
        db_file >> db_json;
    } catch (json::parse_error &e) {
        throw std::runtime_error("Failed to parse JSON");
    }

    // A dataset that is corrupted or references a missing file is
    // quarantined, so the rest of the database stays usable. Any other I/O
    // error (EMFILE, EIO, ENOSPC, EROFS, ...) may be transient, so it stops
    // the startup instead of hiding the dataset until the next restart.
    for (const std::string dataset_fname : db_json["datasets"]) {
        try {
            load_dataset(dataset_fname);
            continue;
        } catch (const std::system_error &e) {
            if (e.code() != std::errc::no_such_file_or_directory) {
                spdlog::error("Failed to load dataset {}: {}", dataset_fname,
                              e.what());
                throw;
            }
            spdlog::error("Quarantined dataset {}: {}", dataset_fname,
                          e.what());
        } catch (const std::runtime_error &e) {
            spdlog::error("Quarantined dataset {}: {}", dataset_fname,
                          e.what());
        } catch (const json::exception &e) {
            spdlog::error("Quarantined dataset {}: {}", dataset_fname,
                          e.what());
        }
        quarantined_datasets.push_back(dataset_fname);
    }

    for (const auto &iterator : db_json["iterators"].items()) {
        DatabaseName name(db_base, "iterator", iterator.key(),
                          iterator.value());
        load_iterator(name);
    }

    config_ = DatabaseConfig(db_json["config"]);
}

void Database::create(const std::string &fname) {
    ExclusiveFile lock(fname);
    if (!lock.is_ok()) {
        throw std::runtime_error("File already exists");
    }
    Database empty(fname, false);
    empty.save();
}

bool Database::can_acquire(const DatabaseLock &newlock) const {
    for (const auto &[k, task] : tasks) {
        if (task->has_lock(newlock)) {
            return false;
        }
    }
    return true;
}

uint64_t Database::allocate_task_id() { return ++last_task_id; }

TaskSpec *Database::allocate_task(const std::string &request,
                                  const std::string &conn_id,
                                  const std::vector<DatabaseLock> &locks) {
    for (const auto &lock : locks) {
        spdlog::info("LOCK: {}", describe_lock(lock));
        if (!std::visit([this](auto &l) { return can_acquire(l); }, lock)) {
            spdlog::warn("Can't lock {}!", describe_lock(lock));
            throw std::runtime_error("Can't acquire lock");
        }
    }
    uint64_t task_id = allocate_task_id();
    uint64_t epoch_ms = get_milli_timestamp();
    auto new_task{
        std::make_unique<TaskSpec>(task_id, conn_id, request, epoch_ms, locks)};
    return tasks.emplace(task_id, std::move(new_task)).first->second.get();
}

TaskSpec *Database::allocate_task() { return allocate_task("N/A", "N/A", {}); }

void Database::save() {
    json db_json;
    auto dataset_names = quarantined_datasets;
    for (const auto *ds : working_datasets) {
        dataset_names.push_back(ds->get_name());
    }
    db_json["datasets"] = dataset_names;

    json iterators_json = std::unordered_map<std::string, std::string>();
    for (const auto &it : iterators) {
        iterators_json[it.first] = it.second.get_name().get_filename();
    }
    db_json["iterators"] = iterators_json;
    db_json["version"] = std::string(ursadb_format_version);

    db_json["config"] = config_.get_raw();

    std::stringstream out;
    out << std::setw(4) << db_json << '\n';
    write_file_atomically(db_base / db_name, out.str());
    spdlog::info("SAVE: {}", std::string(db_name));
}

void Database::load_iterator(const DatabaseName &name) {
    iterators.emplace(name.get_id(), OnDiskIterator::load(name));
    spdlog::info("LOAD: {}", name.get_filename());
}

void Database::load_dataset(const std::string &ds) {
    loaded_datasets.push_back(std::make_unique<OnDiskDataset>(db_base, ds));
    working_datasets.push_back(loaded_datasets.back().get());
    spdlog::info("LOAD: {}", ds);
}

void Database::update_iterator(const DatabaseName &name, uint64_t byte_offset,
                               uint64_t file_offset,
                               std::vector<OnDiskIterator> *to_drop,
                               std::set<std::string> *to_save) {
    auto it = iterators.find(name.get_id());
    if (it == iterators.end()) {
        spdlog::warn("Can't update invalid iterator {}", name.get_id());
        return;
    }
    OnDiskIterator &iter = it->second;
    if (file_offset >= iter.get_total_files()) {
        to_drop->push_back(iter);
        to_save->erase(name.get_id());
        iterators.erase(it);
    } else {
        iter.update_offset(byte_offset, file_offset);
        to_save->insert(name.get_id());
    }
}

void Database::drop_dataset(const std::string &dsname) {
    for (auto it = working_datasets.begin(); it != working_datasets.end();) {
        if ((*it)->get_name() == dsname || (*it)->get_id() == dsname) {
            it = working_datasets.erase(it);
            spdlog::info("DROP: {}", dsname);
        } else {
            ++it;
        }
    }
}

void Database::destroy_dataset(const std::string &dsname) {
    for (auto it = loaded_datasets.begin(); it != loaded_datasets.end();) {
        if ((*it)->get_name() == dsname || (*it)->get_id() == dsname) {
            spdlog::info("DESTROY: {}", dsname);
            (*it)->drop();
            it = loaded_datasets.erase(it);
        } else {
            ++it;
        }
    }
}

void Database::collect_stale_iterators() {
    uint64_t iterator_gc_seconds =
        config_.get(ConfigKey::iterator_gc_seconds());
    if (iterator_gc_seconds == 0) {
        // Zero means that GC is disabled.
        return;
    }

    std::vector<std::string> iterator_drop_list;
    std::time_t now = std::time(nullptr);
    for (const auto &[itername, iter] : iterators) {
        if (now - iter.get_last_read_time() > iterator_gc_seconds) {
            auto lock = IteratorLock(itername);
            if (can_acquire(lock)) {
                // Iterator is not locked, so it's unused, so we can free it.
                // Yes, in theory this is a race condition. But we can't acquire
                // a new lock here since we don't know the task, and chance of
                // this happening is extremely slim (iterator would have to be
                // used in exactly right millisecond after days of inactivity).
                iterator_drop_list.push_back(itername);
            }
        }
    }

    if (iterator_drop_list.empty()) {
        return;
    }

    // Remove the iterators from the db file first, and only then delete
    // their files, so the db file never points to missing iterators.
    const auto old_iterators = iterators;
    std::vector<OnDiskIterator> dropped;
    for (const auto &itername : iterator_drop_list) {
        dropped.push_back(iterators.at(itername));
        iterators.erase(itername);
    }

    try {
        save();
    } catch (const std::exception &e) {
        spdlog::error("Failed to collect stale iterators: {}", e.what());
        iterators = old_iterators;
        return;
    }

    for (auto &iter : dropped) {
        try {
            iter.drop();
        } catch (const std::exception &e) {
            spdlog::error("Failed to remove iterator {}: {}",
                          iter.get_name().get_filename(), e.what());
        }
    }
}

void Database::collect_garbage(
    std::set<DatabaseSnapshot *> &working_snapshots) {
    std::set<std::string> required_datasets;

    for (const auto *ds : working_sets()) {
        required_datasets.insert(ds->get_name());
    }

    for (const auto *snap : working_snapshots) {
        for (const auto *ds : snap->get_datasets()) {
            required_datasets.insert(ds->get_name());
        }
    }

    std::vector<std::string> drop_list;
    for (const auto &set : loaded_sets()) {
        if (required_datasets.count(set->get_name()) == 0) {
            // set is loaded but not required
            drop_list.push_back(set->get_name());
        }
    }

    for (const auto &ds : drop_list) {
        destroy_dataset(ds);
    }

    collect_stale_iterators();
}

void Database::commit_task(const TaskSpec &spec,
                           const std::vector<DBChange> &changes) {
    uint64_t task_id = spec.id();

    // Remember the in-memory state, so a failed commit can be rolled back
    // and the database keeps matching what is on disk.
    const auto old_working = working_datasets;
    const auto old_loaded_count = loaded_datasets.size();
    const auto old_iterators = iterators;
    const auto old_config = config_;
    std::vector<std::pair<OnDiskDataset *, std::string>> toggled_taints;
    // Iterator files are only touched after the new db file is in place.
    std::vector<OnDiskIterator> iterators_to_drop;
    std::set<std::string> iterators_to_save;
    // Popping from an iterator only changes its own metadata file, so the
    // db file is saved only when some other part of the state changed.
    bool db_changed = false;

    try {
        for (const auto &change : changes) {
            if (change.parameter.empty()) {
                spdlog::info("CHANGE: {} {}", db_change_to_string(change.type),
                             change.obj_name);
            } else {
                spdlog::info("CHANGE: {} {} ({})",
                             db_change_to_string(change.type), change.obj_name,
                             change.parameter);
            }
            if (change.type == DbChangeType::Insert) {
                load_dataset(change.obj_name);
            } else if (change.type == DbChangeType::Drop) {
                drop_dataset(change.obj_name);
            } else if (change.type == DbChangeType::Reload) {
                drop_dataset(change.obj_name);
                load_dataset(change.obj_name);
            } else if (change.type == DbChangeType::ToggleTaint) {
                OnDiskDataset *ds = find_working_dataset(change.obj_name);
                if (ds == nullptr) {
                    spdlog::warn("ToggleTaint failed - nonexistent dataset");
                    continue;  // suspicious, but maybe task was delayed?
                }
                ds->toggle_taint(change.parameter);
                toggled_taints.emplace_back(ds, change.parameter);
                ds->save();
            } else if (change.type == DbChangeType::NewIterator) {
                DatabaseName itname =
                    DatabaseName::parse(db_base, change.obj_name);
                load_iterator(itname);
            } else if (change.type == DbChangeType::UpdateIterator) {
                DatabaseName itname =
                    DatabaseName::parse(db_base, change.obj_name);
                std::string param = change.parameter;
                size_t split_loc = param.find(':');
                if (split_loc == std::string::npos) {
                    throw std::runtime_error(
                        "Invalid iterator update parameter");
                }
                uint64_t new_bytes = std::stoull(param.substr(0, split_loc));
                uint64_t new_files = std::stoull(param.substr(split_loc + 1));
                const auto dropped_before = iterators_to_drop.size();
                update_iterator(itname, new_bytes, new_files,
                                &iterators_to_drop, &iterators_to_save);
                if (iterators_to_drop.size() != dropped_before) {
                    db_changed = true;
                }
                continue;
            } else if (change.type == DbChangeType::ConfigChange) {
                std::string keyname = change.obj_name;
                uint64_t value = std::stoull(change.parameter);
                auto key = ConfigKey::parse(keyname);
                if (key) {
                    config_.set(*key, value);
                } else {
                    spdlog::error("Invalid key name in DbChange - bug?");
                }
            } else {
                throw std::runtime_error("unknown change type requested");
            }
            db_changed = true;
        }

        if (db_changed) {
            save();
        }
    } catch (...) {
        spdlog::error("COMMIT: task {} failed, rolling back", task_id);
        working_datasets = old_working;
        // Forget datasets loaded by this task, but keep their files: they are
        // not referenced by the db file and can be removed by ursadb_trim.
        loaded_datasets.erase(loaded_datasets.begin() + old_loaded_count,
                              loaded_datasets.end());
        iterators = old_iterators;
        config_ = old_config;
        for (auto it = toggled_taints.rbegin(); it != toggled_taints.rend();
             ++it) {
            it->first->toggle_taint(it->second);
            try {
                it->first->save();
            } catch (const std::exception &e) {
                spdlog::error("Failed to restore {}: {}", it->first->get_name(),
                              e.what());
            }
        }
        erase_task(task_id);
        throw;
    }

    erase_task(task_id);

    for (auto &iter : iterators_to_drop) {
        try {
            iter.drop();
        } catch (const std::exception &e) {
            spdlog::error("Failed to remove iterator {}: {}",
                          iter.get_name().get_filename(), e.what());
        }
    }

    for (const auto &id : iterators_to_save) {
        auto it = iterators.find(id);
        if (it == iterators.end()) {
            continue;
        }
        try {
            it->second.save();
        } catch (...) {
            // Keep the in-memory iterator in sync with the file on disk.
            it->second = old_iterators.at(id);
            throw;
        }
    }
}

const TaskSpec &Database::get_task(uint64_t task_id) {
    return *tasks.at(task_id).get();
}

void Database::erase_task(uint64_t task_id) { tasks.erase(task_id); }

DatabaseSnapshot Database::snapshot() {
    std::vector<const OnDiskDataset *> cds;
    for (const auto *d : working_datasets) {
        cds.push_back(d);
    }

    std::unordered_map<uint64_t, TaskSpec> taskspecs;
    for (const auto &[k, v] : tasks) {
        taskspecs.emplace(k, *v.get());
    }

    return DatabaseSnapshot(db_name, db_base, config_, iterators, cds,
                            taskspecs, quarantined_datasets);
}

#include "Indexer.h"

#include "Core.h"
#include "MemMap.h"
#include "spdlog/spdlog.h"

Indexer::Indexer(const DatabaseSnapshot *snap,
                 const std::vector<IndexType> &types)
    : snap(snap),
      types(types),
      flat_builder(BuilderType::FLAT, types),
      bitmap_builder(BuilderType::BITMAP, types) {}

Indexer::~Indexer() {
    if (finalized) {
        return;
    }
    for (auto &ds : created_datasets) {
        spdlog::warn("Indexing failed, removing {}", ds->get_name());
        // remove_files never throws, and one file it can't remove doesn't
        // stop it from removing the rest.
        const std::string name = ds->get_name();
        ds.reset();  // close the index files first
        OnDiskDataset::remove_files(snap->db_base, name);
    }
}

void Indexer::index(const std::string &target) {
    DatasetBuilder *builder = &flat_builder;

    try {
        uint64_t file_size = fs::file_size(target);

        if (file_size > 1024 * 1024 * 20) {
            builder = &bitmap_builder;
        }

        if (!builder->can_still_add(file_size)) {
            make_spill(*builder);
        }

        builder->index(target);
    } catch (nonempty_file_error &e) {
        // Truly empty files are indexed. This one only looks empty.
        spdlog::warn("File looks empty but has contents (skip): {}", target);
    } catch (blocking_file_error &e) {
        spdlog::warn("File looks empty but reading it would block (skip): {}",
                     target);
    } catch (unreadable_file_error &e) {
        spdlog::warn("File looks empty and can't be read (skip): {}", target);
    } catch (file_open_error &e) {
        spdlog::warn("Failed to open {} reason: {}", target, e.what());
    } catch (invalid_filename_error &e) {
        spdlog::warn("Illegal file name (skip): {}", target);
    }
}

std::vector<const OnDiskDataset *> Indexer::created_dataset_ptrs() {
    std::vector<const OnDiskDataset *> ptrs;

    for (auto &p : created_datasets) {
        ptrs.push_back(p.get());
    }

    return ptrs;
}

void Indexer::register_dataset(const std::string &dataset_name) {
    created_datasets.emplace_back(
        std::make_unique<OnDiskDataset>(snap->db_base, dataset_name));
}

void Indexer::remove_dataset(const OnDiskDataset *dataset_ptr) {
    for (auto it = created_datasets.begin(); it != created_datasets.end();) {
        if ((*it).get() == dataset_ptr) {
            (*it)->drop();
            it = created_datasets.erase(it);
        } else {
            ++it;
        }
    }
}

void Indexer::make_spill(DatasetBuilder &builder) {
    auto dataset_name = snap->allocate_name().get_filename();
    spdlog::debug("New dataset: {}", dataset_name);
    try {
        builder.save(snap->db_base, dataset_name);
        register_dataset(dataset_name);
    } catch (...) {
        OnDiskDataset::remove_files(snap->db_base, dataset_name);
        throw;
    }
    bool stop = false;

    while (!stop) {
        std::vector<const OnDiskDataset *> candidates =
            OnDiskDataset::get_compact_candidates(created_dataset_ptrs());

        if (candidates.size() >= INDEXER_COMPACT_THRESHOLD) {
            spdlog::debug("Merging {} datasets", candidates.size());
            std::string merged_name = snap->allocate_name().get_filename();
            OnDiskDataset::merge(snap->db_base, merged_name, candidates,
                                 nullptr);
            try {
                register_dataset(merged_name);
            } catch (...) {
                OnDiskDataset::remove_files(snap->db_base, merged_name);
                throw;
            }
            // remove_dataset compares pointers, the new one isn't a candidate.
            for (const auto *ds : candidates) {
                remove_dataset(ds);
            }
        } else {
            spdlog::debug("{} datasets, not merging", candidates.size());
            stop = true;
        }
    }

    builder.clear();
}

std::vector<const OnDiskDataset *> Indexer::finalize() {
    if (!flat_builder.empty()) {
        make_spill(flat_builder);
    }

    if (!bitmap_builder.empty()) {
        make_spill(bitmap_builder);
    }

    finalized = true;
    return created_dataset_ptrs();
}

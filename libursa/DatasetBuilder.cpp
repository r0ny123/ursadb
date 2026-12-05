#include "DatasetBuilder.h"

#include <experimental/filesystem>
#include <fstream>
#include <optional>
#include <set>
#include <utility>

#include "BitmapIndexBuilder.h"
#include "FileSizes.h"
#include "FlatIndexBuilder.h"
#include "Json.h"
#include "MemMap.h"
#include "Utils.h"

namespace {

// True when reading the file gives no bytes at all, not only when its size
// says zero.
bool is_really_empty(const std::string &filepath) {
    std::ifstream in(filepath, std::ifstream::binary);
    if (!in.is_open()) {
        return false;
    }
    char first = 0;
    return !in.get(first) && in.eof() && !in.bad();
}

}  // namespace

DatasetBuilder::DatasetBuilder(BuilderType builder_type,
                               std::vector<IndexType> index_types)
    : builder_type(builder_type), index_types(std::move(index_types)) {
    clear();
}

FileId DatasetBuilder::register_fname(const std::string &fname, uint64_t size) {
    if (fname.find('\n') != std::string::npos ||
        fname.find('\r') != std::string::npos) {
        throw std::runtime_error(
            "file name contains invalid character (either \\r or \\n)");
    }

    auto new_id = static_cast<FileId>(fids.size());
    fids.push_back(fname);
    sizes.push_back(size);
    return new_id;
}

void DatasetBuilder::save(const fs::path &db_base, const std::string &fname) {
    std::set<std::string> index_names;

    for (auto &ndx : indices) {
        std::string ndx_name =
            get_index_type_name(ndx->index_type()) + "." + fname;
        ndx->save(db_base / ndx_name);
        index_names.emplace(ndx_name);
    }

    std::string fname_list = "files." + fname;

    std::ofstream of;
    of.exceptions(std::ofstream::badbit);
    of.open(db_base / fname_list, std::ofstream::binary);

    for (const std::string &filename : fids) {
        of << filename << "\n";
    }
    of.flush();

    std::string fname_sizes = "sizes." + fname;
    FileSizes::write(db_base / fname_sizes, sizes);

    std::set<std::string> taints;
    store_dataset(db_base, fname, index_names, fname_list, std::nullopt, taints,
                  fname_sizes);
}

void DatasetBuilder::force_registered(const std::string &filepath) {
    if (!fids.empty()) {
        if (fids.back() == filepath) {
            return;
        }
    }

    register_fname(filepath, FileSizes::UNKNOWN);
}

void DatasetBuilder::index(const std::string &filepath) {
    if (filepath.find('\r') != std::string::npos ||
        filepath.find('\n') != std::string::npos) {
        throw invalid_filename_error(filepath);
    }

    std::optional<MemMap> mapped;
    try {
        mapped.emplace(filepath);
    } catch (const empty_file_error &) {
        // An empty file has no ngrams, but a rule that requires none (like
        // `filesize == 0`) matches it, so it still gets a file id. Files
        // that only claim to be empty (like the ones in /proc) are skipped
        // as before, because their real contents were never seen.
        if (!is_really_empty(filepath)) {
            throw;
        }
        FileId fid = register_fname(filepath, 0);
        for (auto &ndx : indices) {
            ndx->add_file(fid, nullptr, 0);
        }
        return;
    }
    const MemMap &in = *mapped;

    // The size comes from the same mapping the ngrams are generated from,
    // so it is the length of exactly the bytes that get indexed.
    FileId fid = register_fname(filepath, in.size());

    for (auto &ndx : indices) {
        ndx->add_file(fid, in.data(), in.size());
    }
}

bool DatasetBuilder::can_still_add(uint64_t bytes) const {
    auto can_add_bytes = [bytes, fcount = fids.size()](const auto &ndx) {
        return ndx->can_still_add(bytes, fcount);
    };
    return std::all_of(std::cbegin(indices), std::cend(indices), can_add_bytes);
}

void DatasetBuilder::clear() {
    indices.clear();
    fids.clear();
    sizes.clear();

    for (const auto &index_type : index_types) {
        if (builder_type == BuilderType::FLAT) {
            indices.emplace_back(
                std::make_unique<FlatIndexBuilder>(index_type));
        } else if (builder_type == BuilderType::BITMAP) {
            indices.emplace_back(
                std::make_unique<BitmapIndexBuilder>(index_type));
        } else {
            throw std::runtime_error("unhandled builder type");
        }
    }
}

const char *invalid_filename_error::what() const noexcept {
    return what_message.c_str();
}

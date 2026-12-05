#pragma once

#include <experimental/filesystem>
#include <vector>

#include "Core.h"
#include "IndexBuilder.h"

// TODO get rid of this define
namespace fs = std::experimental::filesystem;

class DatasetBuilder {
   public:
    DatasetBuilder(BuilderType builder_type,
                   std::vector<IndexType> index_types);

    void index(const std::string &filepath);
    void force_registered(const std::string &filepath);
    void save(const fs::path &db_base, const std::string &fname);
    bool can_still_add(uint64_t bytes) const;
    bool empty() const { return fids.empty(); }
    void clear();

   private:
    BuilderType builder_type;
    std::vector<IndexType> index_types;

    std::vector<std::string> fids;
    // Byte length of every registered file, in FileId order. This is the
    // length of the bytes that were actually indexed, not a separate stat.
    std::vector<uint64_t> sizes;
    std::vector<std::unique_ptr<IndexBuilder>> indices;

    FileId register_fname(const std::string &fname, uint64_t size);
};

class invalid_filename_error : public std::runtime_error {
    std::string what_message;

   public:
    explicit invalid_filename_error(const std::string &__arg)
        : runtime_error(__arg) {}

    const char *what() const noexcept;
};

// Thrown for a file that reports size 0 but is not a plain empty file.
class nonempty_file_error : public std::runtime_error {
   public:
    explicit nonempty_file_error(const std::string &arg) : runtime_error(arg) {}
};

class blocking_file_error : public std::runtime_error {
   public:
    explicit blocking_file_error(const std::string &arg) : runtime_error(arg) {}
};

class unreadable_file_error : public std::runtime_error {
   public:
    explicit unreadable_file_error(const std::string &arg)
        : runtime_error(arg) {}
};

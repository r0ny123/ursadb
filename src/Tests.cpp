#define CATCH_CONFIG_MAIN

#include <sys/wait.h>
#include <unistd.h>

#include <cstdlib>
#include <fstream>
#include <iterator>
#include <optional>
#include <string>
#include <utility>
#include <variant>

#include "catch/Catch.h"
#include "libursa/BitmapIndexBuilder.h"
#include "libursa/Database.h"
#include "libursa/DatabaseSnapshot.h"
#include "libursa/DatabaseUpgrader.h"
#include "libursa/FlatIndexBuilder.h"
#include "libursa/IndexBuilder.h"
#include "libursa/OnDiskDataset.h"
#include "libursa/OnDiskIndex.h"
#include "libursa/Query.h"
#include "libursa/QueryParser.h"
#include "libursa/RawFile.h"
#include "libursa/ResultWriter.h"
#include "libursa/Utils.h"

// For string literal ( "xxx"s ).
using namespace std::string_literals;

TriGram gram3_pack(const char (&s)[4]) {
    TriGram v0 = static_cast<uint8_t>(s[0]);
    TriGram v1 = static_cast<uint8_t>(s[1]);
    TriGram v2 = static_cast<uint8_t>(s[2]);
    return (v0 << 16U) | (v1 << 8U) | (v2 << 0U);
}

TriGram text4_pack(const char (&s)[5]) {
    TriGram v0 = get_b64_value(s[0]);
    TriGram v1 = get_b64_value(s[1]);
    TriGram v2 = get_b64_value(s[2]);
    TriGram v3 = get_b64_value(s[3]);
    return (v0 << 18U) | (v1 << 12U) | (v2 << 6U) | (v3 << 0U);
}

template <typename T>
T parse(const std::string &query_text) {
    Command cmd = parse_command(query_text);
    REQUIRE(std::holds_alternative<T>(cmd));
    return std::move(std::get<T>(cmd));
}

QString mqs(const std::string &str) {
    QString out;
    for (const auto &c : str) {
        out.emplace_back(QToken::single(c));
    }
    return out;
}

TEST_CASE("packing 3grams", "[internal]") {
    // pay attention to the input, this covers unexpected sign extension
    // NOLINTNEXTLINE(modernize-raw-string-literal)
    REQUIRE(gram3_pack("\xCC\xBB\xAA") == (TriGram)0xCCBBAAU);
    // NOLINTNEXTLINE(modernize-raw-string-literal)
    REQUIRE(gram3_pack("\xAA\xBB\xCC") == (TriGram)0xAABBCCU);
    REQUIRE(gram3_pack("abc") == (TriGram)0x616263);
}

TEST_CASE("select hexstring without spaces", "[queryparser]") {
    auto cmd = parse<SelectCommand>("select{4d534d};");
    REQUIRE(cmd.get_query() == q(mqs("MSM")));
}

TEST_CASE("select hexstring with spaces", "[queryparser]") {
    auto cmd = parse<SelectCommand>("select { 4d 53 4d };");
    REQUIRE(cmd.get_query() == q(mqs("MSM")));
}

TEST_CASE("select hexstring with mixed spaces", "[queryparser]") {
    auto cmd = parse<SelectCommand>("select { 4d 534d };");
    REQUIRE(cmd.get_query() == q(mqs("MSM")));
}

TEST_CASE("select hexstring with full wildcard", "[queryparser]") {
    QString expect;
    expect.emplace_back(std::move(QToken::single(0x4d)));
    expect.emplace_back(std::move(QToken::wildcard()));
    expect.emplace_back(std::move(QToken::single(0x4d)));

    auto cmd = parse<SelectCommand>("select { 4d ?? 4d };");
    REQUIRE(cmd.get_query() == q(std::move(expect)));
}

TEST_CASE("select hexstring with high wildcard", "[queryparser]") {
    QString expect;
    expect.emplace_back(std::move(QToken::single(0x4d)));
    expect.emplace_back(std::move(QToken::high_wildcard(0x03)));
    expect.emplace_back(std::move(QToken::single(0x4d)));

    auto cmd = parse<SelectCommand>("select { 4d ?3 4d };");
    REQUIRE(cmd.get_query() == q(std::move(expect)));
}

TEST_CASE("select hexstring with low wildcard", "[queryparser]") {
    QString expect;
    expect.emplace_back(std::move(QToken::single(0x4d)));
    expect.emplace_back(std::move(QToken::low_wildcard(0x50)));
    expect.emplace_back(std::move(QToken::single(0x4d)));

    auto cmd = parse<SelectCommand>("select { 4d 5? 4d };");
    REQUIRE(cmd.get_query() == q(std::move(expect)));
}

TEST_CASE("select hexstring with explicit options", "[queryparser]") {
    QString expect;
    expect.emplace_back(std::move(QToken::single(0x4d)));
    expect.emplace_back(std::move(QToken::with_values({0x51, 0x52})));
    expect.emplace_back(std::move(QToken::single(0x4d)));

    auto cmd = parse<SelectCommand>("select { 4d (51 | 52) 4d };");
    REQUIRE(cmd.get_query() == q(std::move(expect)));
}

TEST_CASE("select hexstring with mixed explicit options", "[queryparser]") {
    QString expect;
    expect.emplace_back(std::move(QToken::single(0x4d)));
    expect.emplace_back(std::move(QToken::with_values(
        {0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x5b,
         0x5c, 0x5d, 0x5e, 0x5f, 0x70})));
    expect.emplace_back(std::move(QToken::single(0x4d)));

    auto cmd = parse<SelectCommand>("select { 4d (5? | 70) 4d };");
    REQUIRE(cmd.get_query() == q(std::move(expect)));
}

TEST_CASE("select literal", "[queryparser]") {
    auto cmd = parse<SelectCommand>("select \"MSM\";");
    REQUIRE(cmd.get_query() == q(std::move(mqs("MSM"))));
}

TEST_CASE("select literal with hex escapes", "[queryparser]") {
    auto cmd = parse<SelectCommand>(R"(select "\x4d\x53\x4d";)");
    REQUIRE(cmd.get_query() == q(std::move(mqs("MSM"))));
}

TEST_CASE("select literal with uppercase hex escapes", "[queryparser]") {
    auto cmd = parse<SelectCommand>(R"(select "\x4D\x53\x4D";)");
    REQUIRE(cmd.get_query() == q(std::move(mqs("MSM"))));
}

TEST_CASE("select char escapses", "[queryparser]") {
    auto cmd = parse<SelectCommand>(R"(select "\n\t\r\f\b\\\"";)");
    REQUIRE(cmd.get_query() == q(std::move(mqs("\n\t\r\f\b\\\""))));
}

TEST_CASE("select OR", "[queryparser]") {
    auto cmd = parse<SelectCommand>(R"(select "test" | "cat";)");
    std::vector<Query> expect_or;
    expect_or.emplace_back(q(mqs("test")));
    expect_or.emplace_back(q(mqs("cat")));
    REQUIRE(cmd.get_query() == q_or(std::move(expect_or)));
}

TEST_CASE("select AND", "[queryparser]") {
    auto cmd = parse<SelectCommand>(R"(select "test" & "cat";)");
    std::vector<Query> expect_and;
    expect_and.emplace_back(q(mqs("test")));
    expect_and.emplace_back(q(mqs("cat")));
    REQUIRE(cmd.get_query() == q_and(std::move(expect_and)));
}

TEST_CASE("select operator order", "[queryparser]") {
    auto cmd =
        parse<SelectCommand>(R"(select "cat" | "dog" & "msm" | "monk";)");

    std::vector<Query> expect_or;
    expect_or.emplace_back(q(std::move(mqs("msm"))));
    expect_or.emplace_back(q(std::move(mqs("monk"))));

    std::vector<Query> expect_and;
    expect_and.emplace_back(q(std::move(mqs("dog"))));
    expect_and.emplace_back(q_or(std::move(expect_or)));

    std::vector<Query> expect_final;
    expect_final.emplace_back(q(std::move(mqs("cat"))));
    expect_final.emplace_back(q_and(std::move(expect_and)));

    REQUIRE(cmd.get_query() == q_or(std::move(expect_final)));
}

TEST_CASE("select min .. of", "[queryparser]") {
    auto cmd =
        parse<SelectCommand>(R"(select min 2 of ("xyz", "cat", "hmm");)");
    std::vector<Query> expect_min;
    expect_min.emplace_back(q(std::move(mqs("xyz"))));
    expect_min.emplace_back(q(std::move(mqs("cat"))));
    expect_min.emplace_back(q(std::move(mqs("hmm"))));

    REQUIRE(cmd.get_query() == q_min_of(2, std::move(expect_min)));
}

TEST_CASE("select literal without iterator", "[queryparser]") {
    auto cmd = parse<SelectCommand>("select \"MSM\";");
    REQUIRE(cmd.get_query() == q(std::move(mqs("MSM"))));
    REQUIRE(cmd.iterator_requested() == false);
}

TEST_CASE("select literal into iterator", "[queryparser]") {
    auto cmd = parse<SelectCommand>("select into iterator \"MSM\";");
    REQUIRE(cmd.get_query() == q(std::move(mqs("MSM"))));
    REQUIRE(cmd.iterator_requested() == true);
}

TEST_CASE("select literal with taints", "[queryparser]") {
    auto cmd = parse<SelectCommand>(R"(select with taints ["hmm"] "MSM";)");
    REQUIRE(cmd.get_query() == q(std::move(mqs("MSM"))));
    REQUIRE(cmd.taints() == std::set<std::string>{"hmm"});
}

TEST_CASE("select literal with datasets", "[queryparser]") {
    auto cmd = parse<SelectCommand>(R"(select with datasets ["hmm"] "MSM";)");
    REQUIRE(cmd.get_query() == q(std::move(mqs("MSM"))));
    REQUIRE(cmd.datasets() == std::set<std::string>{"hmm"});
}

TEST_CASE("select literal with datasets and taints", "[queryparser]") {
    auto cmd = parse<SelectCommand>(
        R"(select with taints ["kot"] with datasets ["hmm"] "MSM";)");
    REQUIRE(cmd.get_query() == q(std::move(mqs("MSM"))));
    REQUIRE(cmd.datasets() == std::set<std::string>{"hmm"});
    REQUIRE(cmd.taints() == std::set<std::string>{"kot"});
}

TEST_CASE("compact all command", "[queryparser]") {
    auto cmd = parse<CompactCommand>("compact all;");
    REQUIRE(cmd.get_type() == CompactType::All);
}

TEST_CASE("compact smart command", "[queryparser]") {
    auto cmd = parse<CompactCommand>("compact smart;");
    REQUIRE(cmd.get_type() == CompactType::Smart);
}

TEST_CASE("index command with default types", "[queryparser]") {
    auto cmd = parse<IndexCommand>("index \"cat\";");
    REQUIRE(cmd.get_paths() == std::vector<std::string>{"cat"});
    REQUIRE(cmd.get_index_types() == std::vector{IndexType::GRAM3});
    REQUIRE(cmd.ensure_unique() == true);
}

TEST_CASE("index command with type override", "[queryparser]") {
    auto cmd = parse<IndexCommand>("index \"cat\" with [text4, wide8];");
    REQUIRE(cmd.get_paths() == std::vector<std::string>{"cat"});
    REQUIRE(cmd.get_index_types() ==
            std::vector{IndexType::TEXT4, IndexType::WIDE8});
}

TEST_CASE("index command with nocheck", "[queryparser]") {
    auto cmd = parse<IndexCommand>("index \"cat\" nocheck;");
    REQUIRE(cmd.get_paths() == std::vector<std::string>{"cat"});
    REQUIRE(cmd.ensure_unique() == false);
}

TEST_CASE("index command with empty type override", "[queryparser]") {
    auto cmd = parse<IndexCommand>("index \"cat\" with [];");
    REQUIRE(cmd.get_paths() == std::vector<std::string>{"cat"});
    REQUIRE(cmd.get_index_types().empty());
}

TEST_CASE("index command with escapes", "[queryparser]") {
    auto cmd = parse<IndexCommand>(R"(index "\x63\x61\x74";)");
    REQUIRE(cmd.get_paths() == std::vector<std::string>{"cat"});
}

TEST_CASE("index command with hexstring", "[queryparser]") {
    auto cmd = parse<IndexCommand>("index {63 61 74};");
    REQUIRE(cmd.get_paths() == std::vector<std::string>{"cat"});
}

TEST_CASE("index command with multiple paths", "[queryparser]") {
    auto cmd = parse<IndexCommand>(R"(index "aaa" "bbb";)");
    REQUIRE(cmd.get_paths() == std::vector<std::string>{"aaa", "bbb"});
}

TEST_CASE("index command with taints", "[queryparser]") {
    auto cmd = parse<IndexCommand>(R"(index "aaa" with taints ["kot"];)");
    REQUIRE(cmd.get_paths() == std::vector<std::string>{"aaa"});
    REQUIRE(cmd.taints() == std::set<std::string>{"kot"});
}

TEST_CASE("index from command", "[queryparser]") {
    auto cmd = parse<IndexFromCommand>("index from list \"aaa\";");
    REQUIRE(cmd.get_path_list_fname() == "aaa");
    REQUIRE(cmd.get_index_types() == std::vector{IndexType::GRAM3});
    REQUIRE(cmd.ensure_unique() == true);
}

TEST_CASE("index from command with type override", "[queryparser]") {
    auto cmd = parse<IndexFromCommand>("index from list \"aaa\" with [hash4];");
    REQUIRE(cmd.get_path_list_fname() == "aaa");
    REQUIRE(cmd.get_index_types() == std::vector{IndexType::HASH4});
}

TEST_CASE("index from command with nocheck", "[queryparser]") {
    auto cmd = parse<IndexFromCommand>("index from list \"aaa\" nocheck;");
    REQUIRE(cmd.get_path_list_fname() == "aaa");
    REQUIRE(cmd.ensure_unique() == false);
}

TEST_CASE("dataset.taint command", "[queryparser]") {
    auto cmd = parse<TaintCommand>(R"(dataset "xyz" taint "hmm";)");
    REQUIRE(cmd.get_dataset() == "xyz");
    REQUIRE(cmd.get_mode() == TaintMode::Add);
    REQUIRE(cmd.get_taint() == "hmm");
}

TEST_CASE("dataset.untaint command", "[queryparser]") {
    auto cmd = parse<TaintCommand>(R"(dataset "xyz" untaint "hmm";)");
    REQUIRE(cmd.get_dataset() == "xyz");
    REQUIRE(cmd.get_mode() == TaintMode::Clear);
    REQUIRE(cmd.get_taint() == "hmm");
}

TEST_CASE("iterator.pop command", "[queryparser]") {
    auto cmd = parse<IteratorPopCommand>("iterator \"xyz\" pop 3;");
    REQUIRE(cmd.get_iterator_id() == "xyz");
    REQUIRE(cmd.elements_to_pop() == 3);
}

TEST_CASE("reindex command", "[queryparser]") {
    auto cmd = parse<ReindexCommand>("reindex \"xyz\" with [wide8];");
    REQUIRE(cmd.dataset_id() == "xyz");
    REQUIRE(cmd.get_index_types() == std::vector{IndexType::WIDE8});
}

TEST_CASE("topology command", "[queryparser]") {
    parse<TopologyCommand>("topology;");
}

TEST_CASE("ping command", "[queryparser]") { parse<PingCommand>("ping;"); }

TEST_CASE("status command", "[queryparser]") {
    parse<StatusCommand>("status;");
}

TEST_CASE("get_trigrams", "[ngrams]") {
    std::string str;
    std::vector<TriGram> gram3;

    SECTION("String len < 3") {
        str = "";
        gram3 = get_trigrams(reinterpret_cast<const uint8_t *>(str.c_str()),
                             str.length());
        REQUIRE(gram3.empty());
        str = "a";
        gram3 = get_trigrams(reinterpret_cast<const uint8_t *>(str.c_str()),
                             str.length());
        REQUIRE(gram3.empty());
        str = "aa";
        gram3 = get_trigrams(reinterpret_cast<const uint8_t *>(str.c_str()),
                             str.length());
        REQUIRE(gram3.empty());
    }

    SECTION("String len 3") {
        str = "abc";
        gram3 = get_trigrams(reinterpret_cast<const uint8_t *>(str.c_str()),
                             str.length());
        REQUIRE(gram3[0] == gram3_pack("abc"));
        REQUIRE(gram3.size() == 1);
    }

    SECTION("String len 4") {
        str = "abcd";
        gram3 = get_trigrams(reinterpret_cast<const uint8_t *>(str.c_str()),
                             str.length());
        REQUIRE(gram3[0] == gram3_pack("abc"));
        REQUIRE(gram3[1] == gram3_pack("bcd"));
        REQUIRE(gram3.size() == 2);
    }
}

TEST_CASE("get_b64grams", "[ngrams]") {
    std::string str;
    std::vector<TriGram> gram3;

    str = "";
    gram3 = get_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                         str.length());
    REQUIRE(gram3.empty());
    str = "a";
    gram3 = get_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                         str.length());
    REQUIRE(gram3.empty());
    str = "ab";
    gram3 = get_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                         str.length());
    REQUIRE(gram3.empty());
    str = "abc";
    gram3 = get_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                         str.length());
    REQUIRE(gram3.empty());
    str = "abcd";
    gram3 = get_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                         str.length());
    REQUIRE(gram3.size() == 1);
    REQUIRE(gram3[0] == text4_pack("abcd"));
    str = "abcde";
    gram3 = get_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                         str.length());
    REQUIRE(gram3.size() == 2);
    REQUIRE(gram3[0] == text4_pack("abcd"));
    REQUIRE(gram3[1] == text4_pack("bcde"));
    // NOLINTNEXTLINE(modernize-raw-string-literal)
    str = "abcde\xAAXghi";
    gram3 = get_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                         str.length());
    REQUIRE(gram3.size() == 3);
    REQUIRE(gram3[0] == text4_pack("abcd"));
    REQUIRE(gram3[1] == text4_pack("bcde"));
    REQUIRE(gram3[2] == text4_pack("Xghi"));
}

TEST_CASE("get_wide_b64grams", "[ngrams]") {
    std::string str;
    std::vector<TriGram> gram3;

    str = "";
    gram3 = get_wide_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                              str.length());
    REQUIRE(gram3.empty());
    str = "a";
    gram3 = get_wide_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                              str.length());
    REQUIRE(gram3.empty());
    str = "ab";
    gram3 = get_wide_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                              str.length());
    REQUIRE(gram3.empty());
    str = "abcdefg";
    gram3 = get_wide_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                              str.length());
    REQUIRE(gram3.empty());
    str = std::string("\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00", 10);
    gram3 = get_wide_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                              str.length());
    REQUIRE(gram3.empty());
    str = std::string("a\0b\0c\0d\0", 8);
    gram3 = get_wide_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                              str.length());
    REQUIRE(gram3.size() == 1);
    REQUIRE(gram3[0] == text4_pack("abcd"));
    str = std::string("a\0b\0c\0d\0e\0", 10);
    gram3 = get_wide_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                              str.length());
    REQUIRE(gram3.size() == 2);
    REQUIRE(gram3[0] == text4_pack("abcd"));
    REQUIRE(gram3[1] == text4_pack("bcde"));
    str = std::string("\0a\0b\0c\0d", 8);
    gram3 = get_wide_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                              str.length());
    REQUIRE(gram3.empty());
    str = std::string("\0a\0b\0c\0d\0", 9);
    gram3 = get_wide_b64grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                              str.length());
    REQUIRE(gram3.size() == 1);
    REQUIRE(gram3[0] == text4_pack("abcd"));
}

TEST_CASE("get_h4grams", "[ngrams]") {
    std::string str;
    std::vector<TriGram> gram3;

    str = "";
    gram3 = get_h4grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                        str.length());
    REQUIRE(gram3.empty());
    str = "a";
    gram3 = get_h4grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                        str.length());
    REQUIRE(gram3.empty());
    str = "ab";
    gram3 = get_h4grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                        str.length());
    REQUIRE(gram3.empty());
    str = "abc";
    gram3 = get_h4grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                        str.length());
    REQUIRE(gram3.empty());
    str = "abcd";
    gram3 = get_h4grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                        str.length());
    REQUIRE(gram3.size() == 1);
    REQUIRE(gram3[0] == (gram3_pack("abc") ^ gram3_pack("bcd")));
    str = "abcde";
    gram3 = get_h4grams(reinterpret_cast<const uint8_t *>(str.c_str()),
                        str.length());
    REQUIRE(gram3.size() == 2);
    REQUIRE(gram3[0] == (gram3_pack("abc") ^ gram3_pack("bcd")));
    REQUIRE(gram3[1] == (gram3_pack("bcd") ^ gram3_pack("cde")));
}

TEST_CASE("Compress run symmetry", "[compress_run]") {
    std::stringstream ss;

    std::vector<FileId> fids;
    int last_fid = 0;

    srand(1337);

    for (int i = 0; i < 1000; i++) {
        if (rand() % 100 < 80) {
            last_fid += 1 + rand() % 120;
        } else {
            last_fid += 1 + rand() % 100000;
        }

        fids.push_back(last_fid);
    }

    compress_run(fids, ss);

    std::string s = ss.str();
    const auto *ptr = reinterpret_cast<uint8_t *>(s.data());

    std::vector<FileId> read_fids = read_compressed_run(ptr, ptr + s.length());

    REQUIRE(fids.size() == read_fids.size());

    for (size_t i = 0; i < fids.size(); i++) {
        REQUIRE(fids[i] == read_fids[i]);
    }
}

TEST_CASE("Compress run sanity", "[compress_run]") {
    std::stringstream ss;
    std::vector<FileId> fids = {1, 2, 5, 8, 256 + 8 + 1};
    compress_run(fids, ss);
    std::string s = ss.str();

    REQUIRE(s == std::string("\x01\x00\x02\x02\x80\x02", 6));
}

std::vector<FileId> pick_common(
    int cutoff, const std::vector<const std::vector<uint32_t> *> &sources_raw) {
    std::vector<SortedRun> sources;
    std::vector<SortedRun *> sourceptrs;
    sources.reserve(sources_raw.size());
    sourceptrs.reserve(sources_raw.size());

    for (auto &src : sources_raw) {
        sources.push_back(SortedRun(std::vector<uint32_t>(*src)));
        sourceptrs.push_back(&sources.back());
    }

    auto out{SortedRun::pick_common(cutoff, sourceptrs)};
    return out.decompressed();
}

TEST_CASE("Test pick_common", "[pick_common]") {
    std::vector<FileId> source1 = {1, 2, 3};
    REQUIRE(pick_common(1, {&source1}) == std::vector<FileId>{1, 2, 3});
    REQUIRE(pick_common(2, {&source1}).empty());

    std::vector<FileId> source2 = {3, 4, 5};
    REQUIRE(pick_common(1, {&source1, &source2}) ==
            std::vector<FileId>{1, 2, 3, 4, 5});
    REQUIRE(pick_common(2, {&source1, &source2}) == std::vector<FileId>{3});

    std::vector<FileId> source3 = {1, 2, 3};
    REQUIRE(pick_common(1, {&source1, &source3}) ==
            std::vector<FileId>{1, 2, 3});
    REQUIRE(pick_common(2, {&source1, &source3}) ==
            std::vector<FileId>{1, 2, 3});

    std::vector<FileId> source4 = {4, 5, 6};
    REQUIRE(pick_common(1, {&source1, &source4}) ==
            std::vector<FileId>{1, 2, 3, 4, 5, 6});
    REQUIRE(pick_common(2, {&source1, &source4}).empty());

    REQUIRE(pick_common(1, {&source1, &source2, &source4}) ==
            std::vector<FileId>{1, 2, 3, 4, 5, 6});
    REQUIRE(pick_common(2, {&source1, &source2, &source4}) ==
            std::vector<FileId>{3, 4, 5});
    REQUIRE(pick_common(3, {&source1, &source2, &source4}).empty());

    REQUIRE(pick_common(1, {&source1, &source2, &source3}) ==
            std::vector<FileId>{1, 2, 3, 4, 5});
    REQUIRE(pick_common(2, {&source1, &source2, &source3}) ==
            std::vector<FileId>{1, 2, 3});
    REQUIRE(pick_common(3, {&source1, &source2, &source3}) ==
            std::vector<FileId>{3});

    std::vector<FileId> source5 = {};
    REQUIRE(pick_common(1, {&source5}).empty());
    REQUIRE(pick_common(2, {&source5, &source5}).empty());
    REQUIRE(pick_common(1, {&source1, &source5}) ==
            std::vector<FileId>{1, 2, 3});
    REQUIRE(pick_common(1, {&source5, &source1}) ==
            std::vector<FileId>{1, 2, 3});
    REQUIRE(pick_common(2, {&source1, &source1, &source5}) ==
            std::vector<FileId>{1, 2, 3});
    REQUIRE(pick_common(2, {&source1, &source5, &source1}) ==
            std::vector<FileId>{1, 2, 3});
}

namespace {

class TemporaryDirectory {
   public:
    fs::path path;

    TemporaryDirectory() {
        auto pattern =
            (fs::temp_directory_path() / "ursadb-test-XXXXXX").string();
        REQUIRE(::mkdtemp(pattern.data()) != nullptr);
        path = pattern;
    }

    ~TemporaryDirectory() {
        std::error_code error;
        fs::remove_all(path, error);
    }
};

template <typename Operation>
void check_io_error_in_child(Operation operation) {
    // Bound regressions that hang or terminate the process.
    const pid_t child = ::fork();
    REQUIRE(child >= 0);
    if (child == 0) {
        ::alarm(2);
        try {
            operation();
        } catch (const std::runtime_error &) {
            _exit(0);
        }
        _exit(1);
    }

    int status = 0;
    REQUIRE(::waitpid(child, &status, 0) == child);
    REQUIRE(status == 0);
}

}  // namespace

TEST_CASE("pread reports an incomplete read at EOF", "[durability][b2]") {
    TemporaryDirectory tmp;
    const auto path = tmp.path / "truncated";
    std::ofstream(path) << "a";

    check_io_error_in_child([&] {
        RawFile file(path);
        char bytes[2];
        file.pread(bytes, sizeof(bytes), 0);
    });
}

TEST_CASE("run writer reports a full disk without terminating",
          "[durability][k2]") {
    check_io_error_in_child([] {
        RawFile file("/dev/full", O_WRONLY);
        PosixRunWriter writer(file.get());
        writer.write(0);
        writer.flush();
    });
}

TEST_CASE("dataset allocation reports an unusable directory",
          "[durability][b3]") {
    TemporaryDirectory tmp;
    DatabaseSnapshot snapshot("db.ursa", tmp.path / "missing", {}, {}, {}, {});
    check_io_error_in_child([&] { snapshot.allocate_name(); });

    DatabaseSnapshot valid("db.ursa", tmp.path, {}, {}, {}, {});
    const auto first = valid.allocate_name();
    const auto second = valid.allocate_name();
    CHECK(first.get_filename() != second.get_filename());
    CHECK(fs::is_regular_file(first.get_full_path()));
    CHECK(fs::is_regular_file(second.get_full_path()));
}

TEST_CASE("opening an index checks its footer", "[durability][b4]") {
    TemporaryDirectory tmp;
    const auto path = tmp.path / "index";
    constexpr uint64_t header_size = 16;
    constexpr uint64_t file_size =
        header_size + 1 + (NUM_TRIGRAMS + 1) * sizeof(uint64_t);
    const uint32_t header[] = {DB_MAGIC, 6,
                               static_cast<uint32_t>(IndexType::GRAM3), 0};
    RawFile out(path, O_CREAT | O_RDWR, 0600);
    out.write(header, 4);

    SECTION("footer is missing") {
        REQUIRE_THROWS_WITH(OnDiskIndex{path}, Catch::Contains("too small"));
    }
    SECTION("footer is zero filled") {
        REQUIRE(::ftruncate(out.get(), file_size) == 0);
        REQUIRE_THROWS_WITH(OnDiskIndex{path}, Catch::Contains("footer"));
    }
    SECTION("last offset extends into the footer") {
        REQUIRE(::ftruncate(out.get(), file_size) == 0);
        uint64_t first = header_size;
        REQUIRE(::pwrite(out.get(), &first, sizeof(first), header_size + 1) ==
                sizeof(first));
        const uint64_t last = header_size + 2;
        REQUIRE(::pwrite(out.get(), &last, sizeof(last),
                         file_size - sizeof(last)) == sizeof(last));
        REQUIRE_THROWS_WITH(OnDiskIndex{path}, Catch::Contains("footer"));
    }
}

TEST_CASE("open skips a broken dataset and keeps its manifest entry",
          "[durability][b13]") {
    TemporaryDirectory tmp;
    const auto path = tmp.path / "db.ursa";
    const std::string good = "set.good.db.ursa";
    const std::string bad = "set.bad.db.ursa";
    Database::create(path);
    {
        Database db(path);
        std::ofstream(tmp.path / "files.good") << "/sample\n";
        store_dataset(tmp.path, good, {}, "files.good", std::nullopt, {});
        db.commit_task(*db.allocate_task(), {{DbChangeType::Insert, good}});
    }
    json manifest;
    std::ifstream(path) >> manifest;
    manifest["datasets"].insert(manifest["datasets"].begin(), bad);
    std::ofstream(path) << manifest;
    std::ofstream(tmp.path / bad) << "{";

    {
        // Only one Database may hold the file lock, so close it first.
        Database db(path);
        REQUIRE(db.working_sets().size() == 1);
        CHECK(db.working_sets().front()->get_name() == good);
        db.save();
        CHECK(fs::is_regular_file(tmp.path / bad));
    }

    std::ofstream(tmp.path / "files.bad") << "/repaired-sample\n";
    store_dataset(tmp.path, bad, {}, "files.bad", std::nullopt, {});
    Database repaired(path);
    CHECK(repaired.working_sets().size() == 2);
}

TEST_CASE("upgrade preserves supported configuration", "[durability][b15]") {
    TemporaryDirectory tmp;
    const auto path = tmp.path / "db.ursa";
    std::ofstream(path) << R"({"datasets":[],"config":{"database_workers":8,
                               "max_mem_size":2147483648}})";
    migrate_version(path.string());
    Database db(path);
    CHECK(db.config().get(ConfigKey::database_workers()) == 8);
    CHECK(db.config().get_raw().count("max_mem_size") == 0);
}

TEST_CASE("iterator counts round trip at 64 bits", "[durability][b11]") {
    TemporaryDirectory tmp;
    const auto path = tmp.path / "db.ursa";
    Database::create(path);
    Database db(path);
    auto snapshot = db.snapshot();
    auto data = snapshot.allocate_name("iterator");
    auto meta = snapshot.derive_name(data, "itermeta");
    std::ofstream(data.get_full_path()) << "first\nsecond\n";

    IteratorPopCommand cmd(meta.get_id(), 4294967297);
    OnDiskIterator::construct(meta, data, cmd.elements_to_pop());
    db.load_iterator(meta);

    Task task(db.allocate_task());
    std::vector<std::string> out;
    uint64_t position = 0;
    uint64_t total = 0;
    db.snapshot().read_iterator(&task, meta.get_id(), cmd.elements_to_pop(),
                                &out, &position, &total);
    CHECK(total == 4294967297);
    CHECK(position == 2);
    CHECK(out == std::vector<std::string>{"first", "second"});
}

TEST_CASE("dataset metadata is replaced atomically", "[durability][b1]") {
    TemporaryDirectory tmp;
    const auto path = tmp.path / "set.test.db.ursa";
    const std::set<std::string> old_taints{"old"};
    const std::set<std::string> new_taints{"new"};
    std::ofstream(tmp.path / "files.test") << "/sample\n";
    store_dataset(tmp.path, path.filename(), {}, "files.test", std::nullopt,
                  old_taints);

    SECTION("a reader that already opened the file sees the old metadata") {
        std::ifstream old_file(path);
        store_dataset(tmp.path, path.filename(), {}, "files.test", std::nullopt,
                      new_taints);
        json old_meta;
        old_file >> old_meta;
        CHECK(old_meta["taints"] == old_taints);

        json new_meta;
        std::ifstream(path) >> new_meta;
        CHECK(new_meta["taints"] == new_taints);
    }
    SECTION("failed serialization leaves the previous metadata in place") {
        REQUIRE_THROWS(store_dataset(tmp.path, path.filename(), {},
                                     "files.test", std::nullopt, {"\xff"}));
        json saved;
        std::ifstream(path) >> saved;
        CHECK(saved["taints"] == old_taints);
    }
}

TEST_CASE("failed commit preserves the working database", "[durability][b1]") {
    TemporaryDirectory tmp;
    const auto path = tmp.path / "db.ursa";
    const auto saved_path = tmp.path / "saved.ursa";
    Database::create(path);
    // Reopening needs the first handle closed (it holds the file lock).
    std::optional<Database> holder(std::in_place, path);
    Database &db = *holder;

    SECTION("manifest replacement fails") {
        const auto key = ConfigKey::database_workers();
        const auto original = db.config().get(key);
        fs::rename(path, saved_path);
        fs::create_directory(path);

        auto *task = db.allocate_task();
        REQUIRE_THROWS(
            db.commit_task(*task, {{DbChangeType::ConfigChange, key.key(),
                                    std::to_string(original + 1)}}));
        CHECK(db.config().get(key) == original);
        CHECK(db.current_tasks().empty());

        fs::remove(path);
        fs::rename(saved_path, path);
        db.commit_task(*db.allocate_task(),
                       {{DbChangeType::ConfigChange, key.key(),
                         std::to_string(original + 1)}});
        holder.reset();
        Database reopened(path);
        CHECK(reopened.config().get(key) == original + 1);
    }
    SECTION("an invalid replacement follows a drop") {
        const std::string dataset = "set.test.db.ursa";
        std::ofstream(tmp.path / "files.test") << "/sample\n";
        store_dataset(tmp.path, dataset, {}, "files.test", std::nullopt, {});
        db.commit_task(*db.allocate_task(), {{DbChangeType::Insert, dataset}});

        auto *task = db.allocate_task();
        REQUIRE_THROWS(db.commit_task(
            *task, {{DbChangeType::Drop, dataset},
                    {DbChangeType::Insert, "set.missing.db.ursa"}}));
        CHECK(db.working_sets().size() == 1);
        CHECK(db.current_tasks().empty());
        std::set<DatabaseSnapshot *> snapshots;
        db.collect_garbage(snapshots);
        CHECK(fs::is_regular_file(tmp.path / dataset));
        holder.reset();
        Database reopened(path);
        CHECK(reopened.working_sets().size() == 1);
    }
    SECTION("a drained iterator survives a failed manifest replacement") {
        auto snap = db.snapshot();
        auto data = snap.allocate_name("iterator");
        auto meta = snap.derive_name(data, "itermeta");
        std::ofstream(data.get_full_path()) << "/sample\n";
        OnDiskIterator::construct(meta, data, 1);
        db.commit_task(*db.allocate_task(),
                       {{DbChangeType::NewIterator, meta.get_filename()}});
        fs::rename(path, saved_path);
        fs::create_directory(path);

        REQUIRE_THROWS(db.commit_task(
            *db.allocate_task(),
            {{DbChangeType::UpdateIterator, meta.get_filename(), "8:1"}}));
        CHECK(db.current_tasks().empty());
        CHECK(fs::is_regular_file(meta.get_full_path()));
        CHECK(fs::is_regular_file(data.get_full_path()));

        fs::remove(path);
        fs::rename(saved_path, path);
        holder.reset();
        Database reopened(path);
        CHECK(reopened.get_iterators().count(meta.get_id()) == 1);
    }
}

uint64_t find_max_batch(const std::vector<IndexMergeHelper> &indexes,
                        uint32_t trigram, uint64_t max_bytes);

TEST_CASE("find_max_batch never exceeds the batch", "[merge]") {
    // Two indexes, each with a 600-byte run for the last ngram only.
    const uint64_t max_bytes = 1000;
    std::vector<IndexMergeHelper> idx;
    for (int k = 0; k < 2; k++) {
        std::vector<uint64_t> off(NUM_TRIGRAMS + 1, 16);
        off[NUM_TRIGRAMS] = 16 + 600;
        idx.emplace_back(nullptr, 1000, std::move(off));
    }
    for (uint32_t start : {0U, NUM_TRIGRAMS - 2, NUM_TRIGRAMS - 1}) {
        uint64_t n = find_max_batch(idx, start, max_bytes);
        uint64_t bytes = 0;
        for (auto &i : idx) {
            bytes += i.run(start, n).size();
        }
        REQUIRE((bytes <= max_bytes));
        REQUIRE((start + n <= NUM_TRIGRAMS));
    }
    // The last ngram alone does not fit: the caller must merge it unbatched.
    REQUIRE((find_max_batch(idx, NUM_TRIGRAMS - 1, max_bytes) == 0));
    // Everything fits: the batch runs to the end.
    REQUIRE((find_max_batch(idx, 0, 1200) == NUM_TRIGRAMS));
}

namespace {

std::string read_file(const fs::path &path) {
    std::ifstream in(path, std::ios::binary);
    return std::string(std::istreambuf_iterator<char>(in),
                       std::istreambuf_iterator<char>());
}

}  // namespace

TEST_CASE("unbatched merge gives the same index as a batched one", "[merge]") {
    fs::path dir = fs::temp_directory_path() /
                   ("ursadb_test_merge_" + std::to_string(getpid()));
    fs::remove_all(dir);
    fs::create_directories(dir);

    // Three small indexes with overlapping and distinct ngrams.
    std::vector<std::vector<std::string>> sources = {
        {"commonstring abc", "commonstring xyz", "unique one"},
        {"commonstring def"},
        {"another commonstring", "abcdef", "zzzz", "commonstring 123"},
    };
    std::vector<OnDiskIndex> indexes;
    for (size_t i = 0; i < sources.size(); i++) {
        FlatIndexBuilder builder(IndexType::GRAM3);
        for (size_t f = 0; f < sources[i].size(); f++) {
            const std::string &data = sources[i][f];
            builder.add_file(f, reinterpret_cast<const uint8_t *>(data.data()),
                             data.size());
        }
        fs::path fname = dir / ("gram3.in" + std::to_string(i));
        builder.save(fname);
        indexes.emplace_back(fname);
    }

    auto merge = [&](const std::string &name, uint64_t max_batch_bytes) {
        std::vector<IndexMergeHelper> helpers;
        for (size_t i = 0; i < indexes.size(); i++) {
            helpers.emplace_back(&indexes[i], sources[i].size(),
                                 indexes[i].read_run_offsets());
        }
        OnDiskIndex::on_disk_merge(dir, name, IndexType::GRAM3, helpers,
                                   nullptr, max_batch_bytes);
        return read_file(dir / name);
    };

    std::string normal = merge("gram3.normal", OnDiskIndex::MAX_BATCH_BYTES);
    // With a 1-byte batch every non-empty ngram is merged unbatched.
    std::string tiny = merge("gram3.tiny", 1);
    // With a few bytes, small ngrams are batched and the common ones are not.
    std::string small = merge("gram3.small", 4);
    fs::remove_all(dir);

    REQUIRE((normal.size() > 16));
    REQUIRE((tiny == normal));
    REQUIRE((small == normal));
}

TEST_CASE("numbers out of range are parse errors", "[queryparser]") {
    REQUIRE_THROWS_AS(parse_command("iterator \"abc\" pop 99999999999999;"),
                      std::runtime_error);
    REQUIRE_THROWS_AS(
        parse_command("iterator \"abc\" pop 99999999999999999999999;"),
        std::runtime_error);
    REQUIRE_THROWS_AS(parse_command("config set \"merge_max_files\" "
                                    "99999999999999999999999;"),
                      std::runtime_error);
    REQUIRE_THROWS_AS(parse_command("select min 99999999999 of (\"abc\");"),
                      std::runtime_error);
    REQUIRE((parse<IteratorPopCommand>("iterator \"abc\" pop 4000000000;")
                 .elements_to_pop() == 4000000000ULL));
}

TEST_CASE("operator chains become one n-ary node", "[queryparser]") {
    auto cmd = parse<SelectCommand>(R"(select "a" | "b" | "c";)");
    std::vector<Query> expect_or;
    expect_or.emplace_back(q(mqs("a")));
    expect_or.emplace_back(q(mqs("b")));
    expect_or.emplace_back(q(mqs("c")));
    Query expected = q_or(std::move(expect_or));
    REQUIRE((cmd.get_query() == expected));

    // Operators still group to the right: a & b & (c | d | (e & f)).
    cmd = parse<SelectCommand>(R"(select "a" & "b" & "c" | "d" | "e" & "f";)");
    std::vector<Query> inner_and;
    inner_and.emplace_back(q(mqs("e")));
    inner_and.emplace_back(q(mqs("f")));
    std::vector<Query> mid_or;
    mid_or.emplace_back(q(mqs("c")));
    mid_or.emplace_back(q(mqs("d")));
    mid_or.emplace_back(q_and(std::move(inner_and)));
    std::vector<Query> outer_and;
    outer_and.emplace_back(q(mqs("a")));
    outer_and.emplace_back(q(mqs("b")));
    outer_and.emplace_back(q_or(std::move(mid_or)));
    expected = q_and(std::move(outer_and));
    REQUIRE((cmd.get_query() == expected));
}

namespace {

std::string chain_query(int n, const std::string &op) {
    std::string q = "select ";
    for (int i = 0; i < n; i++) {
        q += (i != 0 ? op : "") + "\"abcd\"";
    }
    return q + ";";
}

std::string alternating_query(int n) {
    std::string q = "select ";
    for (int i = 0; i < n; i++) {
        q += (i == 0 ? "" : (i % 2 == 0 ? " | " : " & ")) + "\"abcd\""s;
    }
    return q + ";";
}

std::string nested_query(int n) {
    return "select " + std::string(n, '(') + "\"abcd\"" + std::string(n, ')') +
           ";";
}

std::string nested_min_of_query(int n) {
    std::string q = "select ";
    for (int i = 0; i < n; i++) {
        q += "min 1 of (";
    }
    return q + "\"abcd\"" + std::string(n, ')') + ";";
}

}  // namespace

TEST_CASE("deep queries are rejected, real ones accepted", "[queryparser]") {
    // Chains of one operator are flat, however long.
    REQUIRE((parse<SelectCommand>(chain_query(100000, " | "))
                 .get_query()
                 .as_queries()
                 .size() == 100000));
    parse<SelectCommand>(chain_query(100000, " & "));
    // A big rule pack: thousands of bracketed rules OR-ed together.
    std::string pack = "select (";
    for (int r = 0; r < 4000; r++) {
        pack += (r != 0 ? " | ((" : "((");
        for (int i = 0; i < 512; i++) {
            pack += (i != 0 ? " | " : "") + std::string("\"abcd\"");
        }
        pack += ") & min 1 of ((\"ab\" & \"cd\"), \"ef\" | \"gh\"))";
    }
    pack += ");";
    parse<SelectCommand>(pack);
    // Nesting up to the limit is fine.
    parse<SelectCommand>(nested_query(999));
    parse<SelectCommand>(nested_min_of_query(999));
    parse<SelectCommand>(alternating_query(999));
    // Operators inside strings and hex do not count.
    parse<SelectCommand>("select \"" + std::string(20000, '(') + "\";");
    parse<SelectCommand>("select {41 (42|43) 44};");
    // Deeper input is rejected before it can overflow the stack.
    REQUIRE_THROWS_AS(parse_command(nested_query(1001)), std::runtime_error);
    REQUIRE_THROWS_AS(parse_command(nested_min_of_query(1001)),
                      std::runtime_error);
    REQUIRE_THROWS_AS(parse_command(alternating_query(1003)),
                      std::runtime_error);
    REQUIRE_THROWS_AS(parse_command(nested_query(100000)), std::runtime_error);
}

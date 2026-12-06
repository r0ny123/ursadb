#define CATCH_CONFIG_MAIN

#include <fcntl.h>
#include <sys/wait.h>
#include <unistd.h>

#include <algorithm>
#include <cstdlib>
#include <fstream>
#include <iterator>
#include <limits>
#include <optional>
#include <random>
#include <set>
#include <sstream>
#include <string>
#include <utility>
#include <variant>
#include <vector>
#include <zmq.hpp>

#include "catch/Catch.h"
#include "libursa/BitmapIndexBuilder.h"
#include "libursa/Database.h"
#include "libursa/DatabaseName.h"
#include "libursa/DatabaseSnapshot.h"
#include "libursa/DatabaseUpgrader.h"
#include "libursa/DatasetBuilder.h"
#include "libursa/FlatIndexBuilder.h"
#include "libursa/IndexBuilder.h"
#include "libursa/Indexer.h"
#include "libursa/OnDiskDataset.h"
#include "libursa/OnDiskIndex.h"
#include "libursa/Query.h"
#include "libursa/QueryParser.h"
#include "libursa/RawFile.h"
#include "libursa/Responses.h"
#include "libursa/ResultWriter.h"
#include "libursa/SortedRun.h"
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

TEST_CASE("wide literal with hex escapes", "[queryparser][b16]") {
    // YARA treats wide "\x41" exactly like wide "A": 41 00.
    auto escaped = parse<SelectCommand>(R"(select w"\x41";)");
    auto plain = parse<SelectCommand>(R"(select w"A";)");
    REQUIRE(escaped.get_query() == plain.get_query());
    REQUIRE(plain.get_query() == q(mqs("A\0"s)));

    auto mixed = parse<SelectCommand>(R"(select w"\x41B\x43";)");
    REQUIRE(mixed.get_query() == q(mqs("A\0B\0C\0"s)));

    QString expect;
    expect.emplace_back(QToken::wildcard());
    expect.emplace_back(QToken::single('\0'));
    expect.emplace_back(QToken::single('A'));
    expect.emplace_back(QToken::single('\0'));
    Query expected = q(std::move(expect));
    auto wildcard = parse<SelectCommand>(R"(select w"\x??A";)");
    REQUIRE(wildcard.get_query() == expected);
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

TEST_CASE("query equality looks at every field", "[queryparser][b19]") {
    auto min_of = [](uint32_t count) {
        std::vector<Query> subqueries;
        subqueries.emplace_back(q(mqs("xyz")));
        subqueries.emplace_back(q(mqs("cat")));
        subqueries.emplace_back(q(mqs("hmm")));
        return q_min_of(count, std::move(subqueries));
    };
    auto cmd =
        parse<SelectCommand>(R"(select min 2 of ("xyz", "cat", "hmm");)");
    REQUIRE(cmd.get_query() == min_of(2));
    REQUIRE_FALSE(cmd.get_query() == min_of(3));

    // Planned primitives have no text, only an ngram.
    Query gram_a(PrimitiveQuery(IndexType::GRAM3, gram3_pack("abc")));
    Query gram_b(PrimitiveQuery(IndexType::GRAM3, gram3_pack("abd")));
    Query text_a(PrimitiveQuery(IndexType::TEXT4, gram3_pack("abc")));
    REQUIRE(gram_a ==
            Query(PrimitiveQuery(IndexType::GRAM3, gram3_pack("abc"))));
    REQUIRE_FALSE(gram_a == gram_b);
    REQUIRE_FALSE(gram_a == text_a);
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

TEST_CASE("index command with types, taints and nocheck",
          "[queryparser][b23]") {
    auto cmd = parse<IndexCommand>(
        R"(index "aaa" "bbb" with [text4, hash4] with taints ["kot"] nocheck;)");
    REQUIRE(cmd.get_paths() == std::vector<std::string>{"aaa", "bbb"});
    REQUIRE(cmd.get_index_types() ==
            std::vector{IndexType::TEXT4, IndexType::HASH4});
    REQUIRE(cmd.taints() == std::set<std::string>{"kot"});
    REQUIRE(cmd.ensure_unique() == false);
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

TEST_CASE("wide8 plans require only grams indexed for the file",
          "[ngrams][wide8]") {
    std::mt19937 random(1);
    const auto alphabet = "abcdefghijklmnopqrstuvwxyzABCXYZ012789 \n"s;
    size_t required_grams = 0;

    for (int sample = 0; sample < 1000; ++sample) {
        std::string buffer(1 + random() % 20, '\0');
        for (auto &byte : buffer) {
            byte = static_cast<char>(random() % 256);
        }
        if (sample % 3 != 0) {
            const size_t ascii_length = random() % 8;
            for (size_t i = 0; i < ascii_length; ++i) {
                buffer += alphabet[random() % alphabet.size()];
            }
            const size_t wide_length = 4 + random() % 12;
            for (size_t i = 0; i < wide_length; ++i) {
                buffer += alphabet[random() % alphabet.size()];
                buffer += '\0';
            }
        }

        const auto indexed = get_wide_b64grams(
            reinterpret_cast<const uint8_t *>(buffer.data()), buffer.size());
        for (size_t start = 0; start + 8 <= buffer.size(); ++start) {
            const size_t length = 8 + random() % (buffer.size() - start - 7);
            const auto plan =
                q(mqs(buffer.substr(start, length))).plan({IndexType::WIDE8});
            INFO("file bytes: " << bin_str_to_hex(buffer));
            CAPTURE(sample, start, length);
            for (const auto &query : plan.as_queries()) {
                const auto gram = query.as_ngram().trigram;
                REQUIRE((std::find(indexed.begin(), indexed.end(), gram) !=
                         indexed.end()));
                ++required_grams;
            }
        }
    }
    REQUIRE((required_grams > 0));
}

TEST_CASE("wide8 plans use known preceding bytes", "[ngrams][wide8]") {
    const auto wide = "61 00 62 00 63 00 64 00"s;
    const auto plan = [](const std::string &hex) {
        return parse<SelectCommand>("select {" + hex + "};")
            .get_query()
            .plan({IndexType::WIDE8});
    };

    CHECK(plan(wide).as_queries().empty());
    CHECK(plan("?? " + wide).as_queries().empty());
    CHECK(plan("20 " + wide).as_queries().empty());
    CHECK(plan("0A " + wide).as_queries().empty());
    for (const auto prefix : {"00 ", "01 ", "FF "}) {
        CAPTURE(prefix);
        const auto queries = plan(prefix + wide);
        REQUIRE((queries.as_queries().size() == 1));
        CHECK(
            (queries.as_queries()[0].as_ngram().trigram == text4_pack("abcd")));
    }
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

// ---- iterator and namecache integrity ----

#include <fstream>

#include "libursa/OnDiskFileIndex.h"
#include "libursa/OnDiskIterator.h"

namespace {

fs::path make_test_dir(const std::string &tag) {
    fs::path dir = fs::temp_directory_path() /
                   ("ursa_test_" + tag + "_" + std::to_string(::getpid()));
    fs::remove_all(dir);
    fs::create_directories(dir);
    return dir;
}

// Creates an iterator over `names` the way the daemon does, returns its meta
// name. The data file is written with FileResultWriter.
DatabaseName make_iterator(const fs::path &dir,
                           const std::vector<std::string> &names) {
    DatabaseName data(dir, "iterator", "abcd", "iterator.abcd.db.ursa");
    DatabaseName meta(dir, "itermeta", "abcd", "itermeta.abcd.db.ursa");
    FileResultWriter writer(data.get_full_path().string());
    for (const auto &n : names) {
        writer.push_back(n);
    }
    writer.finish();
    OnDiskIterator::construct(meta, data, writer.get_file_count());
    return meta;
}

}  // namespace

TEST_CASE("iterator remembers the datasets it skipped", "[iterator]") {
    TemporaryDirectory tmp;
    DatabaseName data(tmp.path, "iterator", "abcd", "iterator.abcd.db.ursa");
    DatabaseName meta(tmp.path, "itermeta", "abcd", "itermeta.abcd.db.ursa");
    std::ofstream(data.get_full_path()) << "first\n";

    SECTION("the list survives a save and a reload") {
        OnDiskIterator::construct(meta, data, 1, {"set.bad.db.ursa"});
        auto loaded = OnDiskIterator::load(meta);
        CHECK(loaded.get_quarantined() ==
              std::vector<std::string>{"set.bad.db.ursa"});
        loaded.save();
        CHECK(OnDiskIterator::load(meta).get_quarantined() ==
              std::vector<std::string>{"set.bad.db.ursa"});
    }

    SECTION("metadata without the key reads as an empty list") {
        OnDiskIterator::construct(meta, data, 1);
        std::ifstream in(meta.get_full_path());
        json j;
        in >> j;
        in.close();
        j.erase("quarantined_datasets");
        std::ofstream(meta.get_full_path()) << j.dump();
        CHECK(OnDiskIterator::load(meta).get_quarantined().empty());
    }
}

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
    CHECK(cmd.elements_to_pop() == 4294967297);
    // The data file only holds two names, so pop just those.
    db.snapshot().read_iterator(&task, meta.get_id(), 2, &out, &position,
                                &total);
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

TEST_CASE("iterator data name is the data file", "[iterator]") {
    fs::path dir = make_test_dir("c3");
    DatabaseName meta = make_iterator(dir, {"/a", "/b"});
    OnDiskIterator it = OnDiskIterator::load(meta);
    REQUIRE(it.get_name().get_filename() == "itermeta.abcd.db.ursa");
    REQUIRE(it.get_data_name().get_filename() == "iterator.abcd.db.ursa");
    REQUIRE(it.get_data_name().get_filename() != it.get_name().get_filename());
    fs::remove_all(dir);
}

TEST_CASE("iterator read refreshes last read time", "[iterator]") {
    fs::path dir = make_test_dir("c2");
    DatabaseName meta = make_iterator(dir, {"/a", "/b", "/c"});
    OnDiskIterator it = OnDiskIterator::load(meta);
    // Pretend the iterator was created two days ago.
    std::ofstream(meta.get_full_path()) << R"({"byte_offset": 0,
        "file_offset": 0, "total_files": 3,
        "backing_storage": "iterator.abcd.db.ursa",
        "last_read_timestamp": 1000})";
    it = OnDiskIterator::load(meta);
    REQUIRE(it.get_last_read_time() == 1000);
    std::vector<std::string> out;
    it.pop(1, &out);
    it.update_offset(it.get_byte_offset(), it.get_file_offset());
    REQUIRE(std::time(nullptr) - it.get_last_read_time() < 60);
    fs::remove_all(dir);
}

TEST_CASE("iterator pop returns every name in order", "[iterator]") {
    fs::path dir = make_test_dir("pop");
    DatabaseName meta = make_iterator(dir, {"/a", "/bb", "/ccc"});
    OnDiskIterator it = OnDiskIterator::load(meta);
    std::vector<std::string> out;
    it.pop(2, &out);
    REQUIRE(out == std::vector<std::string>{"/a", "/bb"});
    REQUIRE(it.get_file_offset() == 2);
    out.clear();
    it.pop(10, &out);
    REQUIRE(out == std::vector<std::string>{"/ccc"});
    REQUIRE(it.get_file_offset() == 3);
    REQUIRE(it.get_byte_offset() == 12);
    fs::remove_all(dir);
}

TEST_CASE("iterator pop fails on a missing data file", "[iterator]") {
    fs::path dir = make_test_dir("c4a");
    DatabaseName meta = make_iterator(dir, {"/a", "/b"});
    OnDiskIterator it = OnDiskIterator::load(meta);
    fs::remove(it.get_data_name().get_full_path());
    std::vector<std::string> out;
    REQUIRE_THROWS(it.pop(2, &out));
    REQUIRE(out.empty());
    fs::remove_all(dir);
}

TEST_CASE("iterator pop fails on a truncated data file", "[iterator]") {
    fs::path dir = make_test_dir("c4b");
    DatabaseName meta = make_iterator(dir, {"/aaaa", "/bbbb", "/cccc"});
    OnDiskIterator it = OnDiskIterator::load(meta);
    SECTION("cut at a name boundary") {
        fs::resize_file(it.get_data_name().get_full_path(), 6);
    }
    SECTION("cut inside a name") {
        fs::resize_file(it.get_data_name().get_full_path(), 9);
    }
    std::vector<std::string> out;
    REQUIRE_THROWS(it.pop(3, &out));
    fs::remove_all(dir);
}

TEST_CASE("result writer refuses to count unwritten names", "[iterator]") {
    if (!fs::exists("/dev/full")) {
        return;
    }
    FileResultWriter writer("/dev/full");
    bool failed = false;
    try {
        // The stream buffers, so the error may surface on push or on finish.
        for (int i = 0; i < 100000; i++) {
            writer.push_back("/some/long/file/name/to/fill/the/buffer");
        }
        writer.finish();
    } catch (const std::runtime_error &) {
        failed = true;
    }
    REQUIRE(failed);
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

void write_files_list(const fs::path &dir, const std::string &fname,
                      const std::vector<std::string> &names) {
    std::ofstream of(dir / fname, std::ofstream::binary);
    for (const auto &n : names) {
        of << n << "\n";
    }
}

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

TEST_CASE("namecache is generated and resolves names", "[namecache]") {
    fs::path dir = make_test_dir("nc");
    std::vector<std::string> names{"/x/a0", "/x/a1", "/x/a22"};
    write_files_list(dir, "files.set.x", names);
    OnDiskFileIndex idx(dir, "files.set.x", "namecache.files.set.x");
    REQUIRE(idx.get_file_count() == 3);
    for (FileId i = 0; i < 3; i++) {
        REQUIRE(idx.get_file_name(i) == names[i]);
    }
    for (const auto &entry : fs::directory_iterator(dir)) {
        // No temporary file is left behind after the rename.
        REQUIRE(entry.path().filename().string().rfind("tmp.", 0) ==
                std::string::npos);
    }
    REQUIRE_THROWS(idx.get_file_name(3));
    fs::remove_all(dir);
}

TEST_CASE("torn namecache is rebuilt, not trusted", "[namecache]") {
    fs::path dir = make_test_dir("c9");
    std::vector<std::string> names;
    names.reserve(11);
    for (int i = 0; i < 11; i++) {
        names.push_back("/A/a" + std::to_string(i));
    }
    write_files_list(dir, "files.set.y", names);
    { OnDiskFileIndex idx(dir, "files.set.y", "namecache.files.set.y"); }
    SECTION("truncated, as after a crash") {
        fs::resize_file(dir / "namecache.files.set.y", 40);
    }
    SECTION("not a multiple of 8") {
        fs::resize_file(dir / "namecache.files.set.y", 43);
    }
    SECTION("empty") { fs::resize_file(dir / "namecache.files.set.y", 0); }
    OnDiskFileIndex idx(dir, "files.set.y", "namecache.files.set.y");
    REQUIRE(idx.get_file_count() == 11);
    for (FileId i = 0; i < 11; i++) {
        REQUIRE(idx.get_file_name(i) == names[i]);
    }
    fs::remove_all(dir);
}

namespace {

void zero_bytes(const fs::path &path, uint64_t from, uint64_t to) {
    std::fstream f(path, std::ios::in | std::ios::out | std::ios::binary);
    f.seekp(from);
    std::string zeros(to - from, '\0');
    f.write(zeros.data(), zeros.size());
}

}  // namespace

TEST_CASE("namecache with a zeroed hole is rebuilt", "[namecache]") {
    // A legacy cache written without an atomic rename can have the right
    // length and the right first and last entries, but a zeroed middle page.
    fs::path dir = make_test_dir("c9hole");
    std::vector<std::string> names;
    names.reserve(11);
    for (int i = 0; i < 11; i++) {
        names.push_back("/A/a" + std::to_string(i));
    }
    write_files_list(dir, "files.set.z", names);
    { OnDiskFileIndex idx(dir, "files.set.z", "namecache.files.set.z"); }
    zero_bytes(dir / "namecache.files.set.z", 16, 48);
    OnDiskFileIndex idx(dir, "files.set.z", "namecache.files.set.z");
    REQUIRE(idx.get_file_count() == 11);
    for (FileId i = 0; i < 11; i++) {
        REQUIRE(idx.get_file_name(i) == names[i]);
    }
    fs::remove_all(dir);
}

TEST_CASE("namecache read rejects non-increasing offsets", "[namecache]") {
    fs::path dir = make_test_dir("c9read");
    write_files_list(dir, "files.set.w", {"/A/a0", "/A/a1", "/A/a2"});
    OnDiskFileIndex idx(dir, "files.set.w", "namecache.files.set.w");
    // Damage the cache after it was loaded and validated.
    zero_bytes(dir / "namecache.files.set.w", 8, 16);
    REQUIRE_THROWS_AS(idx.get_file_name(0), std::runtime_error);
    REQUIRE(idx.get_file_name(2) == "/A/a2");
    fs::remove_all(dir);
}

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

namespace {

std::vector<uint8_t> compressed(const std::vector<FileId> &ids) {
    std::stringstream ss;
    compress_run(ids, ss);
    std::string s = ss.str();
    return std::vector<uint8_t>(s.begin(), s.end());
}

// Intersects `seq` with the compressed `run`, through IntersectionHelper.
std::vector<FileId> and_compressed(std::vector<FileId> seq,
                                   std::vector<uint8_t> run) {
    SortedRun left(std::move(seq));
    SortedRun right(std::move(run));
    left.do_and(right);
    return left.decompressed();
}

std::vector<FileId> decode(const std::vector<uint8_t> &run) {
    return read_compressed_run(run.data(), run.data() + run.size());
}

}  // namespace

TEST_CASE("truncated runs are errors and never read past the end", "[vle]") {
    // The last number has its continuation bit set, so the run ends in the
    // middle of it. The vectors are sized exactly, so a read past the end is
    // a heap overflow under ASan.
    std::vector<uint8_t> run{0x05, 0x80};
    REQUIRE_THROWS_AS(and_compressed({100, 200}, run), std::runtime_error);
    REQUIRE_THROWS_AS(decode(run), std::runtime_error);
    REQUIRE_THROWS_AS(and_compressed({100, 200}, {0x80}), std::runtime_error);
    // Long enough for the 8-byte fast path, truncated at the end.
    std::vector<uint8_t> long_run(20, 0x01);
    long_run.push_back(0xFF);
    REQUIRE_THROWS_AS(decode(long_run), std::runtime_error);
    REQUIRE_THROWS_AS(and_compressed({1000}, long_run), std::runtime_error);
}

TEST_CASE("numbers longer than 64 bits are errors", "[vle]") {
    // Eleven bytes: the shift would reach 70, which is undefined behaviour
    // on a 32 or 64-bit integer.
    std::vector<uint8_t> overlong(10, 0x80);
    overlong.push_back(0x01);
    REQUIRE_THROWS_AS(decode(overlong), std::runtime_error);
    REQUIRE_THROWS_AS(and_compressed({1}, overlong), std::runtime_error);
    // Ten bytes, but the last one holds more than the 64th bit.
    std::vector<uint8_t> too_big(9, 0xFF);
    too_big.push_back(0x02);
    REQUIRE_THROWS_AS(decode(too_big), std::runtime_error);
    // A valid 64-bit number that isn't a valid FileId.
    std::vector<uint8_t> max64(9, 0xFF);
    max64.push_back(0x01);
    REQUIRE_THROWS_AS(decode(max64), std::runtime_error);
    REQUIRE_THROWS_AS(and_compressed({1}, max64), std::runtime_error);
    // Ids past the FileId range, reached through a sum of deltas.
    std::vector<uint8_t> past_max = compressed({0xFFFFFFFFU});
    past_max.push_back(0x00);
    REQUIRE_THROWS_AS(decode(past_max), std::runtime_error);
}

TEST_CASE("ids at the top of the FileId range round trip", "[vle]") {
    std::vector<FileId> ids{0, 0x7FFFFFFFU, 0x80000000U, 0xFFFFFFFEU,
                            0xFFFFFFFFU};
    std::vector<uint8_t> run = compressed(ids);
    REQUIRE(decode(run) == ids);
    REQUIRE(and_compressed({0x7FFFFFFFU, 0xFFFFFFFFU}, run) ==
            std::vector<FileId>{0x7FFFFFFFU, 0xFFFFFFFFU});
    // Small deltas across 0x7fffffff go through the 8-byte fast path, which
    // used to overflow a signed 32-bit counter there.
    std::vector<FileId> dense;
    for (FileId i = 0x7FFFFFF0U; i < 0x80000020U; i += 2) {
        dense.push_back(i);
    }
    REQUIRE(and_compressed({0x7FFFFFFEU, 0x80000000U, 0x80000001U, 0x8000001EU},
                           compressed(dense)) ==
            std::vector<FileId>{0x7FFFFFFEU, 0x80000000U, 0x8000001EU});
    // The same near the very top of the range.
    std::vector<FileId> top;
    for (uint64_t i = 0xFFFFFFE1U; i <= 0xFFFFFFFFU; i += 3) {
        top.push_back(static_cast<FileId>(i));
    }
    REQUIRE(and_compressed({0xFFFFFFE0U, 0xFFFFFFE1U, 0xFFFFFFFFU},
                           compressed(top)) ==
            std::vector<FileId>{0xFFFFFFE1U, 0xFFFFFFFFU});
}

TEST_CASE("run writers refuse ids that don't increase", "[vle]") {
    // This was an assert, compiled out in release builds, and the negative
    // delta was written as a dangling continuation byte.
    std::stringstream ss;
    REQUIRE_THROWS_AS(compress_run({5, 5}, ss), std::runtime_error);
    REQUIRE_THROWS_AS(compress_run({5, 3}, ss), std::runtime_error);

    fs::path dir = make_test_dir("vle_writer");
    RawFile out((dir / "out").string(), O_WRONLY | O_CREAT | O_EXCL, 0600);
    PosixRunWriter writer(out.get());
    writer.write(7);
    REQUIRE_THROWS_AS(writer.write(7), std::runtime_error);
    REQUIRE_THROWS_AS(writer.write(1), std::runtime_error);
    writer.flush();
    fs::remove_all(dir);
}

TEST_CASE("write_raw rejects corrupted source runs", "[vle][merge]") {
    fs::path dir = make_test_dir("vle_raw");
    RawFile out((dir / "out").string(), O_WRONLY | O_CREAT | O_EXCL, 0600);
    PosixRunWriter writer(out.get());

    // A good run is copied and rebased.
    std::vector<uint8_t> good = compressed({1, 2, 300});
    writer.write_raw(10, good.data(), good.data() + good.size());
    writer.flush();
    std::string bytes = read_file(dir / "out");
    const auto *data = reinterpret_cast<const uint8_t *>(bytes.data());
    REQUIRE(read_compressed_run(data, data + bytes.size()) ==
            std::vector<FileId>{11, 12, 310});

    // The first number is truncated. It used to be decoded with no end.
    std::vector<uint8_t> trunc_first{0x80};
    writer.reset();
    REQUIRE_THROWS_AS(writer.write_raw(0, trunc_first.data(),
                                       trunc_first.data() + trunc_first.size()),
                      std::runtime_error);
    // The run ends in the middle of a later number.
    std::vector<uint8_t> trunc_last{0x01, 0x02, 0x81};
    writer.reset();
    REQUIRE_THROWS_AS(writer.write_raw(0, trunc_last.data(),
                                       trunc_last.data() + trunc_last.size()),
                      std::runtime_error);
    // An overlong number in the middle of the run.
    std::vector<uint8_t> overlong{0x01};
    overlong.insert(overlong.end(), 10, 0x80);
    overlong.push_back(0x01);
    writer.reset();
    REQUIRE_THROWS_AS(
        writer.write_raw(0, overlong.data(), overlong.data() + overlong.size()),
        std::runtime_error);
    // Rebasing past the FileId range.
    writer.reset();
    std::vector<uint8_t> high = compressed({0xFFFFFFF0U});
    REQUIRE_THROWS_AS(
        writer.write_raw(0x100, high.data(), high.data() + high.size()),
        std::runtime_error);
    writer.flush();
    fs::remove_all(dir);
}

TEST_CASE("intersection matches std::set_intersection on random runs",
          "[vle][intersection]") {
    std::mt19937_64 rng(20261205);
    auto pick = [&rng](uint64_t lo, uint64_t hi) {
        return std::uniform_int_distribution<uint64_t>(lo, hi)(rng);
    };
    const uint64_t max_id = std::numeric_limits<FileId>::max();
    for (int iter = 0; iter < 20000; iter++) {
        // Start anywhere, but often near the interesting edges.
        uint64_t start;
        switch (pick(0, 3)) {
            case 0:
                start = pick(0, 1000);
                break;
            case 1:
                start = 0x7FFFFFFFU - pick(0, 3000);
                break;
            case 2:
                start = max_id - pick(0, 30000);
                break;
            default:
                start = pick(0, max_id);
        }
        // Mostly small gaps (the 8-byte fast path) with some big ones.
        const uint64_t big_percent = pick(0, 30);
        const uint64_t count = pick(0, 300);
        std::vector<FileId> run_ids;
        for (uint64_t id = start; run_ids.size() < count && id <= max_id;) {
            run_ids.push_back(static_cast<FileId>(id));
            uint64_t gap =
                pick(0, 99) < big_percent ? pick(1, 1U << 20U) : pick(1, 128);
            id += gap;
        }
        // The other side: some ids from the run, some around them.
        std::set<FileId> seq_set;
        const uint64_t seq_count = pick(0, 200);
        for (uint64_t i = 0; i < seq_count; i++) {
            if (!run_ids.empty() && pick(0, 1) == 0) {
                seq_set.insert(run_ids[pick(0, run_ids.size() - 1)]);
            } else {
                uint64_t base = run_ids.empty() ? start : run_ids[0];
                uint64_t v = base + pick(0, 200000);
                if (v <= max_id) {
                    seq_set.insert(static_cast<FileId>(v));
                }
            }
        }
        std::vector<FileId> seq(seq_set.begin(), seq_set.end());

        std::vector<FileId> expected;
        std::set_intersection(seq.begin(), seq.end(), run_ids.begin(),
                              run_ids.end(), std::back_inserter(expected));
        std::vector<uint8_t> run = compressed(run_ids);
        REQUIRE(decode(run) == run_ids);
        REQUIRE(and_compressed(seq, run) == expected);
    }
}

TEST_CASE("flat index offsets above 2 GiB", "[flat][offsets]") {
    fs::path dir = make_test_dir("flat_offsets");
    // Three ngrams, with runs of 1, 2 and 4 bytes.
    std::vector<uint64_t> records{
        (uint64_t{1} << 40U) | 5,
        (uint64_t{2} << 40U) | 300,
        (uint64_t{7} << 40U) | 1,
        (uint64_t{7} << 40U) | 70000,
    };
    for (uint64_t start : {uint64_t{16}, (uint64_t{1} << 31U) - 2,
                           (uint64_t{1} << 32U) - 1, uint64_t{1} << 40U}) {
        fs::path fname = dir / ("ndx" + std::to_string(start));
        RawFile out(fname.string(), O_WRONLY | O_CREAT | O_EXCL, 0600);
        std::vector<uint64_t> offsets(NUM_TRIGRAMS + 1);
        uint64_t end = write_flat_runs(records, out.get(), start, &offsets);
        REQUIRE(end == start + 7);
        REQUIRE(offsets[0] == start);
        REQUIRE(offsets[1] == start);
        REQUIRE(offsets[2] == start + 1);
        REQUIRE(offsets[3] == start + 3);
        REQUIRE(offsets[7] == start + 3);
        REQUIRE(offsets[8] == start + 7);
        REQUIRE(offsets[NUM_TRIGRAMS] == start + 7);
        REQUIRE(fs::file_size(fname) == 7);
    }
    fs::remove_all(dir);
}

TEST_CASE("trim classifies every file ursadb creates", "[trim]") {
    const std::string db = "db.ursa";
    REQUIRE(classify_db_file("db.ursa", db) == DbFileKind::Database);
    REQUIRE(classify_db_file("db.ursa.lock", db) == DbFileKind::Lock);
    for (const char *name :
         {"set.0123abcd.db.ursa", "gram3.set.0123abcd.db.ursa",
          "text4.set.0123abcd.db.ursa", "hash4.set.0123abcd.db.ursa",
          "wide8.set.0123abcd.db.ursa", "files.set.0123abcd.db.ursa",
          "namecache.files.set.0123abcd.db.ursa", "sizes.set.0123abcd.db.ursa",
          "iterator.0123abcd.db.ursa", "itermeta.0123abcd.db.ursa",
          "tmp.0123abcd.db.ursa",
          "tmp.0123abcd.namecache.files.set.11112222.db.ursa",
          "tmp.0123abcd.set.11112222.db.ursa", "tmp-0123abcd-db.ursa",
          "tmp-0123abcd-itermeta.11112222.db.ursa"}) {
        INFO(name);
        REQUIRE(classify_db_file(name, db) == DbFileKind::Owned);
    }
    for (const char *name :
         {"other.ursa", "x.db.ursa", "set.0123abcd.x.db.ursa",
          "gram3.set.0123abcd.x.db.ursa", "tmp.0123abcd.x.db.ursa",
          "tmp-0123abcd-x.db.ursa", "set.0123abcd.other.ursa",
          "set.0123ABCD.db.ursa", "set.0123abc.db.ursa",
          "gram3.0123abcd.db.ursa", "sizes.0123abcd.db.ursa",
          "sizes.set.0123abcd.x.db.ursa", "tmp-xyz-db.ursa",
          "tmp-0123abcd.db.ursa", "db.ursa.bak", "temp.0123abcd.ursa",
          "xdb.ursa", "tmp.0123abcd.x.ursa"}) {
        INFO(name);
        REQUIRE(classify_db_file(name, db) == DbFileKind::Foreign);
    }
}

TEST_CASE("trim never claims another database's files", "[trim]") {
    // Two databases in one folder, where one name ends with the other.
    fs::path dir = make_test_dir("two_dbs");
    Database::create((dir / "db.ursa").string());
    Database::create((dir / "x.db.ursa").string());
    { Database a((dir / "db.ursa").string()); }
    { Database b((dir / "x.db.ursa").string()); }
    std::vector<std::string> ours{"set.aaaaaaaa.db.ursa",
                                  "gram3.set.aaaaaaaa.db.ursa",
                                  "tmp.bbbbbbbb.db.ursa"};
    std::vector<std::string> theirs{
        "set.cccccccc.x.db.ursa",       "gram3.set.cccccccc.x.db.ursa",
        "files.set.cccccccc.x.db.ursa", "itermeta.dddddddd.x.db.ursa",
        "tmp.eeeeeeee.x.db.ursa",       "tmp-eeeeeeee-x.db.ursa"};
    for (const auto &name : ours) {
        std::ofstream(dir / name).flush();
    }
    for (const auto &name : theirs) {
        std::ofstream(dir / name).flush();
    }

    auto others = find_other_databases(dir, "db.ursa");
    REQUIRE(others == std::set<std::string>{"x.db.ursa"});
    REQUIRE(find_other_databases(dir, "x.db.ursa") ==
            std::set<std::string>{"db.ursa"});
    for (const auto &name : ours) {
        INFO(name);
        REQUIRE(classify_db_file(name, "db.ursa", others) == DbFileKind::Owned);
        REQUIRE(classify_db_file(name, "x.db.ursa", {"db.ursa"}) ==
                DbFileKind::Foreign);
    }
    for (const auto &name : theirs) {
        INFO(name);
        REQUIRE(classify_db_file(name, "db.ursa", others) ==
                DbFileKind::Foreign);
        REQUIRE(classify_db_file(name, "x.db.ursa", {"db.ursa"}) ==
                DbFileKind::Owned);
    }
    REQUIRE(classify_db_file("x.db.ursa", "db.ursa", others) ==
            DbFileKind::Foreign);
    REQUIRE(classify_db_file("x.db.ursa.lock", "db.ursa", others) ==
            DbFileKind::Foreign);

    // A database named like a dataset of another one: its files are never
    // claimed by that other database.
    const std::string odd = "set.12345678.db.ursa";
    REQUIRE(classify_db_file(odd, "db.ursa", {odd}) == DbFileKind::Foreign);
    REQUIRE(classify_db_file("tmp.0123abcd.set.12345678.db.ursa", "db.ursa",
                             {odd}) == DbFileKind::Foreign);
    REQUIRE(classify_db_file(odd, "db.ursa") == DbFileKind::Owned);
    fs::remove_all(dir);
}

TEST_CASE("trim keeps files that may be databases", "[trim]") {
    fs::path dir = make_test_dir("trim_guard");
    const std::string db = "db.ursa";
    // (a) a database named like a dataset, with and without a lock file.
    Database::create((dir / "set.abcdef01.db.ursa").string());
    Database::create((dir / "set.abcdef03.db.ursa").string());
    fs::remove(dir / "set.abcdef01.db.ursa.lock");
    fs::remove(dir / "set.abcdef03.db.ursa.lock");
    { Database opened((dir / "set.abcdef03.db.ursa").string()); }
    REQUIRE(fs::exists(dir / "set.abcdef03.db.ursa.lock"));
    REQUIRE(classify_db_file("set.abcdef01.db.ursa", db) == DbFileKind::Owned);
    REQUIRE_FALSE(is_safe_to_claim(dir, "set.abcdef01.db.ursa"));
    REQUIRE_FALSE(is_safe_to_claim(dir, "set.abcdef03.db.ursa"));

    // (b) a database named "lock": other databases' locks are not claimed.
    std::ofstream(dir / "set.abcdef02").flush();
    std::ofstream(dir / "set.abcdef02.lock").flush();
    REQUIRE(classify_db_file("set.abcdef02.lock", "lock") == DbFileKind::Owned);
    REQUIRE_FALSE(is_safe_to_claim(dir, "set.abcdef02.lock"));

    // Real orphans are still claimed: binary, empty, or other JSON.
    std::ofstream(dir / "gram3.set.11111111.db.ursa") << "binary\x01\x02";
    std::ofstream(dir / "set.22222222.db.ursa").flush();
    std::ofstream(dir / "set.33333333.db.ursa")
        << " {\"files\": [], \"indices\": []}";
    for (const char *name : {"gram3.set.11111111.db.ursa",
                             "set.22222222.db.ursa", "set.33333333.db.ursa"}) {
        INFO(name);
        REQUIRE(is_safe_to_claim(dir, name));
    }

    // A lock file next to it protects any file, whatever its contents.
    std::ofstream(dir / "set.55555555.db.ursa") << "binary";
    REQUIRE(is_safe_to_claim(dir, "set.55555555.db.ursa"));
    std::ofstream(dir / "set.55555555.db.ursa.lock").flush();
    REQUIRE_FALSE(is_safe_to_claim(dir, "set.55555555.db.ursa"));

    // Unparseable JSON-looking files are kept.
    std::ofstream(dir / "set.44444444.db.ursa") << "{\"datasets\": [";
    REQUIRE_FALSE(is_safe_to_claim(dir, "set.44444444.db.ursa"));

    // Size alone does not protect a file: a big orphan index is claimed,
    // a big JSON-looking file is kept (it may be a huge database).
    const uintmax_t big = 20 * 1024 * 1024;
    std::ofstream(dir / "gram3.set.66666666.db.ursa") << "binary\x01\x02";
    fs::resize_file(dir / "gram3.set.66666666.db.ursa", big);
    REQUIRE(is_safe_to_claim(dir, "gram3.set.66666666.db.ursa"));
    std::ofstream(dir / "set.77777777.db.ursa") << "\n{\"datasets\": [";
    fs::resize_file(dir / "set.77777777.db.ursa", big);
    REQUIRE_FALSE(is_safe_to_claim(dir, "set.77777777.db.ursa"));
    fs::remove_all(dir);
}

namespace {

std::set<std::string> files_in(const fs::path &dir) {
    std::set<std::string> names;
    for (const auto &entry : fs::directory_iterator(dir)) {
        if (fs::is_regular_file(entry.path())) {
            names.insert(entry.path().filename().string());
        }
    }
    return names;
}

void build_dataset(const fs::path &dir, const std::string &name,
                   const std::vector<std::string> &contents) {
    fs::create_directories(dir / "samples");
    DatasetBuilder builder(BuilderType::FLAT, {IndexType::GRAM3});
    for (size_t i = 0; i < contents.size(); i++) {
        fs::path sample = dir / "samples" / (name + std::to_string(i));
        std::ofstream(sample, std::ios::binary) << contents[i];
        builder.index(sample.string());
    }
    std::ofstream(dir / name).flush();  // reserved, as allocate_name does
    builder.save(dir, name);
}

}  // namespace

TEST_CASE("a failed merge leaves no files behind", "[merge][orphans]") {
    fs::path dir = make_test_dir("merge_orphans");
    build_dataset(dir, "set.aaaaaaaa.db.ursa", {"first sample", "second one"});
    build_dataset(dir, "set.bbbbbbbb.db.ursa", {"third sample", "fourth"});

    // Corrupt one run of the second index: its last number never ends.
    {
        fs::path ndx = dir / "gram3.set.bbbbbbbb.db.ursa";
        std::vector<uint64_t> offsets;
        {
            OnDiskIndex index(ndx.string());
            offsets = index.read_run_offsets();
        }
        uint64_t last_byte = 0;
        for (uint32_t i = 0; i < NUM_TRIGRAMS && last_byte == 0; i++) {
            if (offsets[i + 1] > offsets[i]) {
                last_byte = offsets[i + 1] - 1;
            }
        }
        REQUIRE(last_byte != 0);
        std::fstream f(ndx, std::ios::in | std::ios::out | std::ios::binary);
        f.seekg(last_byte);
        char c;
        f.get(c);
        f.seekp(last_byte);
        f.put(static_cast<char>(c | 0x80));
    }

    std::set<std::string> before = files_in(dir);
    {
        OnDiskDataset a(dir, "set.aaaaaaaa.db.ursa");
        OnDiskDataset b(dir, "set.bbbbbbbb.db.ursa");
        std::ofstream(dir / "set.cccccccc.db.ursa").flush();
        REQUIRE_THROWS_AS(OnDiskDataset::merge(dir, "set.cccccccc.db.ursa",
                                               {&a, &b}, nullptr),
                          std::runtime_error);
    }
    std::set<std::string> after = files_in(dir);
    for (const auto &name : after) {
        INFO(name);
        REQUIRE(name.find("cccccccc") == std::string::npos);
    }
    // Loading the datasets may add namecaches, nothing else changes.
    for (const auto &name : before) {
        REQUIRE(after.count(name) == 1);
    }
    fs::remove_all(dir);
}

TEST_CASE("indexing that never finishes leaves no datasets behind",
          "[indexer][orphans]") {
    fs::path dir = make_test_dir("indexer_orphans");
    std::string db_path = (dir / "db.ursa").string();
    Database::create(db_path);
    // Files over 20 MiB go to the bitmap builder, which spills a dataset
    // every 8 files. Sparse files keep this cheap.
    fs::create_directories(dir / "samples");
    std::vector<std::string> samples;
    for (int i = 0; i < 9; i++) {
        fs::path sample = dir / "samples" / ("big" + std::to_string(i));
        std::ofstream(sample, std::ios::binary) << "sample " << i;
        fs::resize_file(sample, 21 * 1024 * 1024);
        samples.push_back(sample.string());
    }
    std::set<std::string> before = files_in(dir);

    SECTION("dropped before finalize, as when a task fails") {
        Database db(db_path);
        DatabaseSnapshot snap = db.snapshot();
        {
            Indexer indexer(&snap, {IndexType::GRAM3});
            for (const auto &sample : samples) {
                indexer.index(sample);
            }
            // The ninth file made the first eight spill into a dataset.
            REQUIRE(files_in(dir).size() > before.size());
        }
        REQUIRE(files_in(dir) == before);
    }
    SECTION("finalized datasets are kept") {
        Database db(db_path);
        DatabaseSnapshot snap = db.snapshot();
        std::vector<std::string> names;
        {
            Indexer indexer(&snap, {IndexType::GRAM3});
            for (const auto &sample : samples) {
                indexer.index(sample);
            }
            for (const auto *ds : indexer.finalize()) {
                names.push_back(ds->get_name());
            }
        }
        REQUIRE(names.size() == 2);
        for (const auto &name : names) {
            REQUIRE(fs::exists(dir / name));
            REQUIRE(fs::exists(dir / ("gram3." + name)));
        }
    }
    fs::remove_all(dir);
}

TEST_CASE("zmq sockets bind and pass messages", "[zmq]") {
    // The daemon's own setup: a router bound to TCP and to an in-process
    // endpoint. libzmq's internal command queues must be allocated with the
    // alignment they are declared with, or the first bind is undefined
    // behaviour (and a crash with some compilers and CPUs).
    zmq::context_t context(1);
    zmq::socket_t router(context, ZMQ_ROUTER);
    router.bind("tcp://127.0.0.1:*");
    router.bind("inproc://ursadb-test-zmq");

    zmq::socket_t req(context, ZMQ_REQ);
    req.connect("inproc://ursadb-test-zmq");
    req.send(zmq::str_buffer("ping"), zmq::send_flags::none);

    std::vector<zmq::message_t> frames;
    for (;;) {
        zmq::message_t frame;
        REQUIRE(router.recv(frame, zmq::recv_flags::none));
        frames.push_back(std::move(frame));
        if (!frames.back().more()) {
            break;
        }
    }
    REQUIRE(frames.size() == 3);
    REQUIRE(frames[2].to_string() == "ping");

    router.send(frames[0], zmq::send_flags::sndmore);
    router.send(zmq::message_t(), zmq::send_flags::sndmore);
    router.send(zmq::str_buffer("pong"), zmq::send_flags::none);

    zmq::message_t reply;
    REQUIRE(req.recv(reply, zmq::recv_flags::none));
    REQUIRE(reply.to_string() == "pong");
}

TEST_CASE("responses carry raw_names for non-UTF-8 file names", "[protocol]") {
    const std::string bad = "bad\xff\x80name"s;
    const std::string utf8 = "za\xc5\xbc\xc3\xb3\xc5\x82\xc4\x87"s;
    const std::string literal = "lit\\udcff\"name\n\x01"s;

    // Base64 of "bad\xff\x80name"
    const std::string bad_b64 = "YmFk/4BuYW1l";

    json sel =
        json::parse(Response::select({bad, utf8, literal}, {}).to_string());
    REQUIRE(sel["result"]["files"] ==
            json::array({"bad\\xff\\x80name", utf8, literal}));
    REQUIRE(sel["result"]["raw_names"] == json({{"0", bad_b64}}));

    json all_utf8 =
        json::parse(Response::select({utf8, literal}, {}).to_string());
    REQUIRE(all_utf8["result"]["files"] == json::array({utf8, literal}));
    REQUIRE(all_utf8["result"].count("raw_names") == 0);

    json popped = json::parse(
        Response::select_from_iterator({utf8, bad}, 2, 2).to_string());
    REQUIRE(popped["result"]["files"] ==
            json::array({utf8, "bad\\xff\\x80name"}));
    REQUIRE(popped["result"]["raw_names"] == json({{"1", bad_b64}}));

    json popped_utf8 =
        json::parse(Response::select_from_iterator({utf8}, 1, 1).to_string());
    REQUIRE(popped_utf8["result"].count("raw_names") == 0);

    json err = json::parse(Response::error("bad " + bad).to_string());
    REQUIRE(err["error"]["message"] == "bad bad\\xff\\x80name");

    json status = json::parse(Response::status({}, {}).to_string());
    const auto &caps = status["result"]["capabilities"];
    REQUIRE(std::find(caps.begin(), caps.end(), "raw_names") != caps.end());
    REQUIRE(std::find(caps.begin(), caps.end(), "lossless_names") ==
            caps.end());
}

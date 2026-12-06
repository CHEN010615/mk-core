#include "llama.h"

#include <cassert>
#include <iostream>
#include <string>
#include <vector>

// Stdin repeats a line with "add_special n_bytes" followed by exactly n_bytes of UTF-8.
// Stdout gives the runtime metadata, then one line of token IDs per input.
int main(int argc, char **argv) {
    assert(argc == 2);
    llama_backend_init();
    auto params = llama_model_default_params();
    params.vocab_only = true;
    auto *model = llama_model_load_from_file(argv[1], params);
    assert(model);
    const auto *vocab = llama_model_get_vocab(model);
    int byte = 0, user_defined = 0;
    for (int id = 0; id < llama_vocab_n_tokens(vocab); ++id) {
        const auto attr = llama_vocab_get_attr(vocab, id);
        byte += (attr & LLAMA_TOKEN_ATTR_BYTE) != 0;
        user_defined += (attr & LLAMA_TOKEN_ATTR_USER_DEFINED) != 0;
    }
    std::cout << byte << ' ' << user_defined << '\n';

    bool add_special;
    int length;
    while (std::cin >> add_special >> length) {
        const int separator = std::cin.get();
        assert(length >= 0 && separator == '\n');
        std::string text(length, '\0');
        std::cin.read(text.data(), length);
        assert(std::cin);
        // Match mk-embed's port: the text is literal and only the wrapper adds specials.
        int needed = -llama_tokenize(vocab, text.data(), length, nullptr, 0, add_special, false);
        assert(needed >= 0);
        std::vector<llama_token> ids(needed);
        int written = llama_tokenize(vocab, text.data(), length, ids.data(), needed, add_special, false);
        assert(written == needed);
        for (auto id : ids) {
            std::cout << id << ' ';
        }
        std::cout << '\n';
    }
    assert(std::cin.eof());
    llama_model_free(model);
    llama_backend_free();
}

"""Convert the pinned multilingual E5 checkpoint with llama.cpp b12925."""

import argparse
from base64 import b64decode
from hashlib import file_digest
import json
import logging
from pathlib import Path

import torch
from conversion.bert import BertModel, SentencePieceTokenTypes, gguf


INPUT_SHA256 = {
    "config.json": "69137736cab8b8903a07fe8afaafdda25aac55415a12a55d1bffa9f581abf959",
    "model.safetensors": "1a55775f53449dac10a2bcbc312469fac40b96d53198c407081a831f81c98477",
    "tokenizer.json": "0b44a9d7b51c3c62626640cda0e2c2f70fdacdc25bbbd68038369d14ebdf4c39",
    "tokenizer_config.json": "a1d6bc8734a6f635dc158508bef000f8e2e5a759c7d92f984b2c86e5ff53425b",
    "special_tokens_map.json": "d05497f1da52c5e09554c0cd874037a083e1dc1b9cfd48034d1c717f1afc07a7",
    "modules.json": "c6e29747481e8b5dd2b58401966aeac910de39092f90cda9a704b1545f902b04",
    "1_Pooling/config.json": "987f7a67a38fa564c849bb5d277c52ab9088a84368fc0be31a354125aebb12a0",
    "README.md": "0038de97aee16258cecbad7ffda4b4febd6953e747a00e0ddbc8e6ed241e9c1c",
}


class E5BertModel(BertModel):
    model_arch = gguf.MODEL_ARCH.BERT

    def set_vocab(self):
        # E5 uses BERT positions and an XLM-R Unigram vocabulary with HF token IDs.
        tokenizer = json.loads((self.dir_model / "tokenizer.json").read_text(encoding="utf-8"))
        vocab = tokenizer["model"]["vocab"]
        assert tokenizer["model"]["type"] == "Unigram"
        tokens, scores = map(list, zip(*vocab, strict=True))
        kinds = [SentencePieceTokenTypes.NORMAL] * len(tokens)
        for token in tokenizer["added_tokens"]:
            index = token["id"]
            assert token["special"] and tokens[index] == token["content"]
            kinds[index] = SentencePieceTokenTypes.CONTROL
        kinds[tokenizer["model"]["unk_id"]] = SentencePieceTokenTypes.UNKNOWN
        for index in range(len(tokens), self.hparams["vocab_size"]):
            tokens.append(f"[PAD{index}]")
            scores.append(-10000.0)
            kinds.append(SentencePieceTokenTypes.UNUSED)

        writer = self.gguf_writer
        writer.add_tokenizer_model("t5")
        writer.add_tokenizer_pre("default")
        writer.add_token_type_count(self.hparams["type_vocab_size"])
        writer.add_token_list(tokens)
        writer.add_token_scores(scores)
        writer.add_token_types(kinds)
        normalizer, spaces = tokenizer["normalizer"]["normalizers"]
        assert spaces == {"type": "Replace", "pattern": {"Regex": " {2,}"}, "content": " "}
        writer.add_precompiled_charsmap(b64decode(normalizer["precompiled_charsmap"], validate=True))
        writer.add_add_space_prefix(tokenizer["pre_tokenizer"]["add_prefix_space"])
        # b12925 folds whitespace with this UGM flag, including at the edges.
        writer.add_remove_extra_whitespaces(True)
        special = gguf.SpecialVocab(self.dir_model, n_vocab=len(tokens))
        special.add_to_gguf(writer)
        writer.add_add_bos_token(True)
        writer.add_add_eos_token(True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkpoint", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()

    for name, expected in INPUT_SHA256.items():
        with (args.checkpoint / name).open("rb") as source:
            if file_digest(source, "sha256").hexdigest() != expected:
                parser.error(f"SHA-256 mismatch for {name}")

    logging.basicConfig(level=logging.INFO)
    torch.set_num_threads(4)
    E5BertModel(
        args.checkpoint, gguf.LlamaFileType.MOSTLY_Q8_0, args.output,
        model_name="multilingual-e5-small",
    ).write()


if __name__ == "__main__":
    main()

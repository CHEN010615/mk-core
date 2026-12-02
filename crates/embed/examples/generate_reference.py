"""Generate development fixtures using pinned official Transformers weights."""

import argparse
import json
from pathlib import Path

import torch
import torch.nn.functional as F
from transformers import AutoModel, AutoTokenizer


QWEN_QUERY = (
    "Instruct: Given a web search query, retrieve relevant passages that answer the query"
    "\nQuery:"
)
MODELS = {
    "qwen": ("Qwen/Qwen3-Embedding-0.6B", "97b0c614be4d77ee51c0cef4e5f07c00f9eb65b3", "", QWEN_QUERY),
    "e5": ("intfloat/multilingual-e5-small", "614241f622f53c4eeff9890bdc4f31cfecc418b3", "passage: ", "query: "),
}

# Authored for this test. Keep the longest samples together to limit padding.
CORPUS = [
    "Bees visit wildflowers along the canal to collect pollen.",
    "The voting stations published their closing times on Friday.",
    "A semaphore limits the number of concurrent database requests.",
    "How does the park's rainwater collection system work?",
    "The storm damaged the old clock tower near the river.",
    "A recipe for pancakes can use oat milk and lemon zest.",
    "The museum closes during restoration of the courtyard.",
    "Use the cable shield to reduce interference in the signal.",
    "Brass expands slightly when it is heated.",
    "The train travels through two tunnels before reaching the coast.",
    "When was the local election result announced?",
    "Pressure changes as a diver swims beneath the surface.",
    "The optimizer checks the candidate plan before running the query.",
    "A recycled glass bottle has a much smaller environmental footprint.",
    "Her handwriting changed after she recovered from the injury.",
    "The river rose overnight and flooded a nearby bicycle path.",
    "A telescope gathers light reflected from a distant asteroid.",
    "The network gateway records only aggregate measurements.",
    "A flooded basement may need ventilation before repairs start.",
    "You can transfer a sourdough starter to a smaller glass jar.",
    "Copper wire makes a reliable electrical connection.",
    "Yesterday the team set a marathon record in heavy rain.",
    "A professor studied the distribution of folk songs.",
    "A lower price can encourage customers to compare more options.",
    "蜜蜂沿运河采集野花上的花粉。",
    "图书馆周五公布了假期开放时间。",
    "用信号量限制同时运行的数据库请求。",
    "这座公园的雨水收集系统如何运作？",
    "昨晚的暴风雨损坏了河边的钟楼。",
    "面糊可以用燕麦奶和柠檬皮调味。",
    "庭院修缮期间博物馆暂停开放。",
    "屏蔽层能减少线缆中的电磁干扰。",
    "黄铜受热后会轻微膨胀。",
    "列车穿过两条隧道后抵达海岸。",
    "地方选举结果哪天公布？",
    "潜水员下潜时，周围的压力会升高。",
    "优化器在执行查询前会评估候选计划。",
    "回收玻璃瓶可以减少原料和能源消耗。",
    "她康复以后换了一种握笔姿势。",
    "河水连夜上涨，淹没了附近的自行车道。",
    "望远镜收集由遥远小行星反射的光。",
    "网络网关只记录汇总后的测量数据。",
    "地下室进水后，修理前需要通风。",
    "把酸面团酵种装进较小的玻璃罐。",
    "铜线能形成可靠的电气连接。",
    "队伍昨天在暴雨中刷新了马拉松纪录。",
    "研究者调查各地民谣的传播路线。",
    "价格下降以后，顾客会比较更多产品。",
    " ".join(["Air moves through the valley as cool clouds gather over the hill."] * 28),
    " ".join(["A long bridge crosses the river and connects the farms to town."] * 26),
    "夜色降临之后，远处的灯火映在湖面，附近的道路也渐渐安静。" * 14,
    "春天的第一场雨淋湿了田野，土壤和植物迎来了新的生长期。" * 14,
]


@torch.inference_mode()
def embed(model, tokenizer, inputs, last):
    vectors = []
    for start in range(0, len(inputs), 4):
        batch = tokenizer(inputs[start : start + 4], padding=True, return_tensors="pt")
        mask = batch["attention_mask"]
        assert int(mask.sum(dim=1).max()) <= (8192 if last else 512)
        states = model(**batch).last_hidden_state
        if last:
            assert torch.all(mask[:, -1] == 1)  # The Qwen tokenizer pads on the left.
            pooled = states[:, -1]
        else:
            pooled = states.masked_fill(~mask[..., None].bool(), 0).sum(dim=1) / mask.sum(dim=1, keepdim=True)
        vectors.extend(F.normalize(pooled, p=2, dim=1).tolist())
    return vectors


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("model", choices=MODELS)
    parser.add_argument("output", type=Path)
    parser.add_argument("--local-model", type=Path, help="local copy of the pinned official model")
    args = parser.parse_args()
    name, revision, document, query = MODELS[args.model]
    source = args.local_model or name
    last = args.model == "qwen"

    torch.set_num_threads(4)
    tokenizer = AutoTokenizer.from_pretrained(
        source, revision=revision, token=False, padding_side="left" if last else "right",
    )
    model = AutoModel.from_pretrained(
        source, revision=revision, token=False, use_safetensors=True, dtype=torch.float32,
    ).eval()
    body_tokens = tokenizer(CORPUS, add_special_tokens=False)["input_ids"]
    documents = embed(model, tokenizer, [document + text for text in CORPUS], last)
    queries = embed(model, tokenizer, [query + text for text in CORPUS], last)
    records = [
        {"text": text, "body_tokens": len(tokens), "document": doc, "query": qry}
        for text, tokens, doc, qry in zip(CORPUS, body_tokens, documents, queries, strict=True)
    ]
    args.output.write_text(
        json.dumps({"model": args.model, "records": records}, ensure_ascii=False, allow_nan=False) + "\n",
        encoding="utf-8",
    )


if __name__ == "__main__":
    main()

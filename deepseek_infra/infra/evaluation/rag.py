"""In-memory hash and BM25 reference for the offline RAG corpus."""

from __future__ import annotations

import hashlib
import math
import re
from dataclasses import dataclass, field
from pathlib import PurePosixPath



def query_tokens(query: str) -> list[str]:
    normalized = re.sub(r"\s+", " ", query.lower())
    tokens = set(re.findall(r"[a-z0-9_+-]{2,}|[\u4e00-\u9fff]{2,}", normalized))
    for cjk_run in re.findall(r"[\u4e00-\u9fff]{3,}", normalized):
        for index in range(0, len(cjk_run) - 1):
            tokens.add(cjk_run[index : index + 2])
    return sorted(tokens, key=len, reverse=True)[:80]


def bm25_scores(
    query_terms: list[str],
    docs_terms: list[list[str]],
    *,
    k1: float = 1.5,
    b: float = 0.75,
) -> list[float]:
    """Okapi BM25 lexical scores for each candidate doc over the candidate corpus."""
    total = len(docs_terms)
    if total == 0 or not query_terms:
        return [0.0] * total
    unique_query = set(query_terms)
    lengths = [len(terms) for terms in docs_terms]
    avgdl = (sum(lengths) / total) or 1.0
    doc_freq: dict[str, int] = {}
    for terms in docs_terms:
        for term in unique_query.intersection(terms):
            doc_freq[term] = doc_freq.get(term, 0) + 1
    scores: list[float] = []
    for index, terms in enumerate(docs_terms):
        length = lengths[index] or 1
        term_freq: dict[str, int] = {}
        for term in terms:
            if term in unique_query:
                term_freq[term] = term_freq.get(term, 0) + 1
        score = 0.0
        for term, freq in term_freq.items():
            df = doc_freq.get(term, 0)
            idf = math.log(1 + (total - df + 0.5) / (df + 0.5))
            denom = freq + k1 * (1 - b + b * (length / avgdl))
            if denom:
                score += idf * (freq * (k1 + 1)) / denom
        scores.append(score)
    return scores


def hash_embedding(terms: list[str]) -> list[float]:
    vector = [0.0] * 64
    for term in terms:
        digest = hashlib.blake2b(term.encode("utf-8"), digest_size=4).digest()
        value = int.from_bytes(digest, "big")
        vector[value % len(vector)] += -1.0 if value & 1 else 1.0
    norm = math.sqrt(sum(value * value for value in vector))
    return [round(value / norm, 6) for value in vector] if norm > 0 else vector


@dataclass(frozen=True, slots=True)
class DocumentChunk:
    source_id: str
    index: int
    text: str
    name: str = field(init=False)
    terms: list[str] = field(init=False)
    embedding: list[float] = field(init=False)

    def __post_init__(self) -> None:
        terms = query_tokens(self.text)
        object.__setattr__(self, "name", PurePosixPath(self.source_id).name)
        object.__setattr__(self, "terms", terms)
        object.__setattr__(self, "embedding", hash_embedding(terms))


def search(query: str, chunks: list[DocumentChunk], *, limit: int) -> list[DocumentChunk]:
    terms = query_tokens(query)
    vector = hash_embedding(terms)
    lexical_scores = bm25_scores(terms, [chunk.terms for chunk in chunks])
    ranked: list[tuple[int, DocumentChunk]] = []
    for chunk, lexical in zip(chunks, lexical_scores):
        cosine = sum(left * right for left, right in zip(vector, chunk.embedding))
        vector_score = max(0.0, min(1.0, cosine))
        score = round(vector_score * 100 + lexical * 10)
        if score > 0:
            ranked.append((score, chunk))
    ranked.sort(key=lambda pair: (-pair[0], pair[1].name, pair[1].index))
    return [chunk for _, chunk in ranked[:limit]]

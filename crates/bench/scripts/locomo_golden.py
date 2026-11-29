"""Reference vectors for valerie-bench's Rust port of LoCoMo's task_eval/evaluation.py.

normalize_answer, f1_score and f1 are copied verbatim from
snap-research/locomo@3eb6f2c5 task_eval/evaluation.py; score() mirrors the per-line
branch of eval_question_answering. Usage:

    pip install nltk regex numpy
    python -I locomo_golden.py <locomo10.json> <predictions checkpoint.json> <out.json>

The checkpoint supplies real (prediction, gold) pairs: memvid/memvidbench's
data/runs/full-final/checkpoint.json (keys `evaluations[].questionId`, `generatedAnswer`).
Then: VALERIE_LOCOMO_GOLDEN=<out.json> just test matches_python_reference
"""

import json
import string
import sys
from collections import Counter

import numpy as np
import regex
from nltk.stem import PorterStemmer

ps = PorterStemmer()


def normalize_answer(s):

    s = s.replace(',', "")
    def remove_articles(text):
        # return regex.sub(r'\b(a|an|the)\b', ' ', text)
        return regex.sub(r'\b(a|an|the|and)\b', ' ', text)

    def white_space_fix(text):
        return ' '.join(text.split())

    def remove_punc(text):
        exclude = set(string.punctuation)
        return ''.join(ch for ch in text if ch not in exclude)

    def lower(text):
        return text.lower()

    return white_space_fix(remove_articles(remove_punc(lower(s))))


def f1_score(prediction, ground_truth):
    prediction_tokens = [ps.stem(w) for w in normalize_answer(prediction).split()]
    ground_truth_tokens = [ps.stem(w) for w in normalize_answer(ground_truth).split()]
    common = Counter(prediction_tokens) & Counter(ground_truth_tokens)
    num_same = sum(common.values())
    if num_same == 0:
        return 0
    precision = 1.0 * num_same / len(prediction_tokens)
    recall = 1.0 * num_same / len(ground_truth_tokens)
    f1 = (2 * precision * recall) / (precision + recall)
    return f1


def f1(prediction, ground_truth):
    predictions = [p.strip() for p in prediction.split(',')]
    ground_truths = [g.strip() for g in ground_truth.split(',')]
    return np.mean([max([f1_score(prediction, gt) for prediction in predictions]) for gt in ground_truths])


def score(category, output, answer):
    if category == 3:
        answer = answer.split(';')[0].strip()
    if category in [2, 3, 4]:
        return float(f1_score(output, answer))
    if category in [1]:
        return float(f1(output, answer))
    if category in [5]:
        return 1.0 if ('no information available' in output.lower() or 'not mentioned' in output.lower()) else 0.0
    raise ValueError(category)


def gold_answer(qa):
    # The official driver reads qa['answer']; 444 category-5 items only carry
    # adversarial_answer. Category 5 scoring never reads the answer.
    return str(qa['answer']) if 'answer' in qa else str(qa.get('adversarial_answer', ''))


def main():
    data_path, checkpoint_path, out_path = sys.argv[1:4]
    samples = json.load(open(data_path))
    checkpoint = json.load(open(checkpoint_path))
    predictions = {e['questionId']: e['generatedAnswer'] for e in checkpoint['evaluations']}

    texts = []
    scores = []
    for sample in samples:
        conv = sample['conversation']
        for key, value in conv.items():
            if key.startswith('session_') and isinstance(value, list):
                texts.extend(turn['text'] for turn in value)
                texts.extend(turn.get('blip_caption', '') for turn in value)
        for facts in sample['observation'].values():
            for items in facts.values():
                texts.extend(item[0] for item in items)
        texts.extend(sample['session_summary'].values())
        for idx, qa in enumerate(sample['qa']):
            gold = gold_answer(qa)
            texts.append(gold)
            texts.append(qa['question'])
            pred = predictions.get('%s-q%d' % (sample['sample_id'], idx))
            if pred is None:
                continue
            texts.append(pred)
            scores.append({
                'sample_id': sample['sample_id'],
                'qa_index': idx,
                'category': qa['category'],
                'prediction': pred,
                'answer': gold,
                'score': score(qa['category'], pred, gold),
            })

    words = sorted({w for t in texts for w in normalize_answer(t).split()})
    stems = {w: ps.stem(w) for w in words}
    normalized = [{'input': t, 'output': normalize_answer(t)} for t in texts[:3000]]
    json.dump({'stems': stems, 'normalize': normalized, 'scores': scores}, open(out_path, 'w'))
    print('words=%d scores=%d normalize=%d' % (len(stems), len(scores), len(normalized)))


main()

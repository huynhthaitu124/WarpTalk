-- Live caption translation (pipeline MT) is metered as `mt`, per 1K tokens like the other
-- LLM charges. Model-agnostic defaults; per-model rows can be added from the admin rate card.
INSERT INTO subscription.usage_rate_card (id, charge_type, unit, model, unit_price, currency, effective_from, notes)
SELECT gen_random_uuid(), v.charge_type, v.unit, NULL, v.price, 'CRD', now(), 'seed default (model-agnostic)'
FROM (VALUES
    ('mt', '1k_tokens_in', 1.0::numeric),
    ('mt', '1k_tokens_out', 3.0::numeric)
) AS v(charge_type, unit, price)
WHERE NOT EXISTS (
    SELECT 1 FROM subscription.usage_rate_card r
    WHERE r.charge_type = v.charge_type AND r.unit = v.unit AND r.model IS NULL
      AND r.is_active AND r.effective_to IS NULL);

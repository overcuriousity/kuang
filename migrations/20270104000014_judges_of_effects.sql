-- The judges that `effects.judge` names. For a memory these are two, the one that was asked `relied` and the one that was asked
-- `misled`. For a skill there is no second one.
ALTER TABLE effects ADD COLUMN judge_1 TEXT AS (substr(judge, 1, instr(judge || ', ', ', ') - 1)) VIRTUAL;
ALTER TABLE effects ADD COLUMN judge_2 TEXT AS (substr(judge, instr(judge || ', ', ', ') + 2)) VIRTUAL;
-- Whether a judge has ever said something, and what is weighed again once it is known how good it is.
CREATE INDEX effects_judge_1 ON effects(judge_1);
CREATE INDEX effects_judge_2 ON effects(judge_2);

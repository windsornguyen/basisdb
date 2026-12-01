# SQL conformance

BasisDB's SQL measured against the SQLite sqllogictest corpus, run on the
in-process session as the `postgresql` engine by `tests/sql/slt.sh`.
A record is refused when BasisDB answers SQLSTATE 0A000, or when it reads a
table that an earlier refusal left uncreated.

- Date: 2026-12-01
- Corpus: gregrahn/sqllogictest at `c93ac416f05635ff5cc490009add936d9753d01d`

| File | Records | Passed | Failed | Refused | Skipped | First failure |
|---|--:|--:|--:|--:|--:|--:|
| evidence/in1.test | 132 | 2 | 0 | 130 | 84 | - |
| evidence/in2.test | 53 | 0 | 8 | 45 | 1 | 81 |
| evidence/slt_lang_aggfunc.test | 5 | 0 | 0 | 5 | 0 | - |
| evidence/slt_lang_createtrigger.test | 26 | 0 | 0 | 26 | 0 | - |
| evidence/slt_lang_createview.test | 15 | 0 | 0 | 15 | 10 | - |
| evidence/slt_lang_dropindex.test | 8 | 0 | 0 | 8 | 0 | - |
| evidence/slt_lang_droptable.test | 12 | 0 | 0 | 12 | 0 | - |
| evidence/slt_lang_droptrigger.test | 12 | 0 | 0 | 12 | 0 | - |
| evidence/slt_lang_dropview.test | 13 | 0 | 0 | 13 | 0 | - |
| evidence/slt_lang_reindex.test | 7 | 1 | 1 | 5 | 0 | 37 |
| evidence/slt_lang_replace.test | 14 | 0 | 2 | 12 | 0 | 48 |
| evidence/slt_lang_update.test | 27 | 0 | 0 | 27 | 0 | - |
| index/between/1/slt_good_0.test | 10022 | 0 | 20 | 10002 | 0 | 23219 |
| select1.test | 1031 | 0 | 0 | 1031 | 0 | - |
| select2.test | 1031 | 0 | 0 | 1031 | 0 | - |
| select3.test | 3351 | 0 | 0 | 3351 | 0 | - |
| select4.test | 3857 | 0 | 0 | 3857 | 0 | - |
| select5.test | 1436 | 0 | 0 | 1436 | 0 | - |
| **Total** | 21052 | 3 | 31 | 21018 | 95 |  |

Passed 3 of 21052 records run (0.0%), refused 21018 (99.8%).

| Refusal | Records |
|---|--:|
| Its table was not created, because an earlier statement was refused. | 17180 |
| BasisDB does not support joins. | 2546 |
| BasisDB does not support set operations, VALUES or nested queries. | 1000 |
| BasisDB does not support SELECT without FROM. | 105 |
| BasisDB does not support this statement. | 68 |
| BasisDB does not support the column type VARCHAR(40). | 64 |
| BasisDB does not support the column type VARCHAR(8). | 10 |
| BasisDB does not support a table without a primary key. | 9 |
| BasisDB does not support the column type VARCHAR(30). | 9 |
| BasisDB does not support the column option UNIQUE. | 5 |

-- The rows of a version 1 library that the import of commit c116c60 wrote: a copy of three photos, then a second
-- copy that a failpoint stopped after the step `renamed` of d.jpg. The source paths are shortened to /src/first
-- and /src/second. The migration test runs this on a database with schema version 1.
INSERT INTO camera VALUES(1,'Maker','Cam');
INSERT INTO item VALUES(1,'photo',1714564800,1,19844,1,NULL,NULL,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,100,80,NULL,1,NULL,0.01,NULL,NULL,NULL);
INSERT INTO item VALUES(2,'photo',1714651200,1,19845,2,NULL,NULL,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,100,80,NULL,1,NULL,0.01,NULL,NULL,NULL);
INSERT INTO item VALUES(3,'photo',1797262487,0,20801,3,NULL,NULL,0,0,0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,100,80,NULL,1,NULL,0.01,NULL,NULL,NULL);
INSERT INTO file VALUES(1,x'323032342f30352f30312f612e6a7067','a.jpg',118,1797262487782114732,x'62870b4cd7bdb653d657cda6256d5d46079d3760d37b5ebb341c97ac1bea36b0','fake','ok',NULL,NULL);
INSERT INTO file VALUES(2,x'323032342f30352f30322f622e6a7067','b.jpg',118,1797262487785149398,x'5c5fc329f6de7cfe1a8368cf8588b5894d3a82df53e98395d14ccf1b7311c22b','fake','ok',NULL,NULL);
INSERT INTO file VALUES(3,x'756e64617465642f632e6a7067','c.jpg',109,1797262487785171585,x'3daf2955fd71f9061ce1b436cfa3d316c7df74e277241f8f13d2dc63670d9d1b','fake','ok',NULL,NULL);
INSERT INTO version VALUES(1,1,0,1,1797262488608);
INSERT INTO version VALUES(2,2,0,2,1797262488608);
INSERT INTO version VALUES(3,3,0,3,1797262488608);
INSERT INTO imported_hash VALUES(x'3daf2955fd71f9061ce1b436cfa3d316c7df74e277241f8f13d2dc63670d9d1b',1797262488608,3);
INSERT INTO imported_hash VALUES(x'5c5fc329f6de7cfe1a8368cf8588b5894d3a82df53e98395d14ccf1b7311c22b',1797262488608,2);
INSERT INTO imported_hash VALUES(x'62870b4cd7bdb653d657cda6256d5d46079d3760d37b5ebb341c97ac1bea36b0',1797262488608,1);
INSERT INTO import_job VALUES(1,x'2f7372632f6669727374','copy',1797262487840,1797262488616);
INSERT INTO import_job VALUES(2,x'2f7372632f7365636f6e64','copy',1797262488644,NULL);
INSERT INTO import_op VALUES(1,2,x'2f7372632f7365636f6e642f642e6a7067',x'2e7665726e696369612f746d702f322d31',x'323032342f30352f30312f642e6a7067',x'6f18c8d88d7b6f07f9aad99e7585f701f59f9464a1333ab619a370d1dac863e4','renamed');
INSERT INTO sqlite_sequence VALUES('item',3);
INSERT INTO item_fts (rowid, name, title, description, tags, event, camera, people, caption) VALUES(1, 'a.jpg', NULL, NULL, NULL, NULL, 'Maker Cam', NULL, NULL);
INSERT INTO item_fts (rowid, name, title, description, tags, event, camera, people, caption) VALUES(2, 'b.jpg', NULL, NULL, NULL, NULL, 'Maker Cam', NULL, NULL);
INSERT INTO item_fts (rowid, name, title, description, tags, event, camera, people, caption) VALUES(3, 'c.jpg', NULL, NULL, NULL, NULL, 'Maker Cam', NULL, NULL);

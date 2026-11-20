ALTER TABLE accounts ADD COLUMN egress_node TEXT CHECK (egress_node IN ('ama-0', 'ama-1'));

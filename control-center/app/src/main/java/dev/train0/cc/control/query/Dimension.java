package dev.train0.cc.control.query;

import java.sql.ResultSet;
import java.sql.SQLException;

/**
 * Whitelisted aggregation dimensions. The SQL fragments are compile-time constants; a request can only
 * select one of these constants, never inject SQL text.
 */
public enum Dimension {

    RULE("rule",
            "r.rule_index AS dim_rule_index",
            "r.rule_index",
            "dim_rule_index ASC"),

    ACTION("action",
            "r.action AS dim_action",
            "r.action",
            "dim_action ASC"),

    DST_PORT("dst_port",
            "r.dst_port AS dim_dst_port",
            "r.dst_port",
            "dim_dst_port ASC"),

    SRC_PREFIX("src_prefix",
            "r.family AS dim_family, r.src_prefix AS dim_src_prefix, "
                    + "(CASE WHEN r.family = 4 THEN rw.src_prefix_v4_bits ELSE rw.src_prefix_v6_bits END) AS dim_prefix_bits",
            "r.family, r.src_prefix, "
                    + "(CASE WHEN r.family = 4 THEN rw.src_prefix_v4_bits ELSE rw.src_prefix_v6_bits END)",
            "dim_family ASC, dim_src_prefix ASC, dim_prefix_bits ASC");

    private final String key;
    private final String selectList;
    private final String groupByList;
    private final String orderByList;

    Dimension(String key, String selectList, String groupByList, String orderByList) {
        this.key = key;
        this.selectList = selectList;
        this.groupByList = groupByList;
        this.orderByList = orderByList;
    }

    /** Response value for {@code group_by} / {@code by}; also the cursor / sample-count key prefix. */
    public String key() {
        return key;
    }

    public String selectList() {
        return selectList;
    }

    public String groupByList() {
        return groupByList;
    }

    public String orderByList() {
        return orderByList;
    }

    /** Reads the dimension columns selected by {@link #selectList()} and builds a stable group key. */
    public GroupRow readGroup(ResultSet rs) throws SQLException {
        return switch (this) {
            case RULE -> {
                int value = rs.getInt("dim_rule_index");
                yield new GroupRow("rule:" + value, value, null, null, null);
            }
            case ACTION -> {
                int value = rs.getInt("dim_action");
                yield new GroupRow("action:" + value, null, value, null, null);
            }
            case DST_PORT -> {
                int value = rs.getInt("dim_dst_port");
                yield new GroupRow("dst_port:" + value, null, null, value, null);
            }
            case SRC_PREFIX -> {
                int family = rs.getInt("dim_family");
                byte[] bytes = rs.getBytes("dim_src_prefix");
                int bits = rs.getInt("dim_prefix_bits");
                String cidr = IpFormat.formatCidr(family, bytes, bits);
                yield new GroupRow("src_prefix:" + cidr, null, null, null, cidr);
            }
        };
    }
}
